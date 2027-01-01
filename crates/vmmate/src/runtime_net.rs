//! The controller side of an environment's network (docs/designs/network.md): the switches it
//! keeps (internet on or off per environment and per app), the policy file it writes for the
//! environment's broker, and the log summary. The broker itself is `egress/net.rs`.

use std::os::unix::fs::OpenOptionsExt;

use super::*;
use crate::egress::net::{Limits, Policy};

/// Cached once-per-process value of `VMMATE_AGENT_INTERNET_TEST` (read at startup before any
/// child process can inherit it).
static AGENT_INTERNET_TEST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Whether `VMMATE_AGENT_INTERNET_TEST=1` was set on this controller process (read once).
pub fn agent_internet_test_process() -> bool {
    *AGENT_INTERNET_TEST.get_or_init(|| vmmate_switches::AGENT_INTERNET_TEST.on())
}

/// Read `VMMATE_AGENT_INTERNET_TEST` once for this controller process and remove it
/// from the process environment so no child process or environment can inherit it.
///
/// # Safety
/// Must be called before spawning any threads (same requirement as `std::env::remove_var`).
pub unsafe fn init_agent_internet_test() -> bool {
    let on = agent_internet_test_process();
    // SAFETY: caller guarantees single-threaded startup before any thread exists.
    unsafe { std::env::remove_var(vmmate_switches::AGENT_INTERNET_TEST.vmmate_name()) };
    on
}

/// Whether `k` is `VMMATE_AGENT_INTERNET_TEST` (never forwarded to child
/// processes, helpers, resident controllers, or sandboxed environments).
pub(crate) fn is_agent_internet_test_var(k: &str) -> bool {
    k.strip_prefix("VMMATE_") == Some(vmmate_switches::AGENT_INTERNET_TEST.suffix)
}

/// The person's and agents' switches for one environment, kept in its controller record
/// (outside the environment: the guest can never change them).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NetSwitches {
    /// The environment's internet is off (the switch; the broker stays and refuses).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internet_off: bool,
    /// Apps (Windows image file names, lowercased) whose internet is off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps_off: Vec<String>,
    /// Limits other than the defaults (`egress::net::Limits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    /// The person turned the environment's internet off: an agent cannot turn it back on
    /// (review finding 3, 2026-10-27).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub person_off: bool,
    /// Apps the person turned off: an agent cannot turn them back on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub person_apps_off: Vec<String>,
}

impl NetSwitches {
    pub fn is_default(&self) -> bool {
        *self == NetSwitches::default()
    }

    /// Merge two switch snapshots so any "off" set in either version wins (`person_off`,
    /// `internet_off`, `person_apps_off`, `apps_off`), keeping `other`'s limits if set else
    /// `self`'s. Used during `env_reset` so an "off" the person sets mid-reset never gets lost.
    pub(crate) fn merge_offs_win(&self, other: &NetSwitches) -> NetSwitches {
        let mut apps_off = self.apps_off.clone();
        for a in &other.apps_off {
            if !apps_off.contains(a) {
                apps_off.push(a.clone());
            }
        }
        let mut person_apps_off = self.person_apps_off.clone();
        for a in &other.person_apps_off {
            if !person_apps_off.contains(a) {
                person_apps_off.push(a.clone());
            }
        }
        NetSwitches {
            internet_off: self.internet_off || other.internet_off,
            apps_off,
            limits: other.limits.clone().or_else(|| self.limits.clone()),
            person_off: self.person_off || other.person_off,
            person_apps_off,
        }
    }
}

/// What a new environment gets when its creator does not say (network.md "Defaults"): the
/// person's environments have the internet, an agent's are
/// offline. The person can change their default
/// (`network_set` without an environment; the status-bar app's switch).
pub const DEFAULT_FILE: &str = "network-default.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DefaultFile {
    internet: bool,
}

/// An app name as the person or an agent writes it: the Windows image's file name
/// ("Firefox.exe" or a path ending in it), matched case-insensitively.
fn app_key(s: &str) -> Result<String> {
    let base = s.rsplit(['\\', '/']).next().unwrap_or(s).trim();
    let k = crate::egress::wire::app_name(base);
    if k == "?" {
        return Err(Error::InvalidArgument(format!(
            "app {:?}: a Windows program's file name, e.g. firefox.exe",
            crate::grants::untrusted_text(s, 64)
        )));
    }
    Ok(k)
}

/// Whether a base or environment is on the person's always-offline list under `home` (or the
/// list exists and cannot be read, which fails closed).
pub(crate) fn always_offline_at(home: &Path, base: &str, recipe: Option<&str>) -> bool {
    let list = crate::alwaysoffline::load(home);
    match &list {
        crate::alwaysoffline::List::Absent => false,
        crate::alwaysoffline::List::Damaged => true,
        crate::alwaysoffline::List::Words(_) => {
            if list.matches(base)
                || recipe.is_some_and(|r| r == crate::recipebase::UNKNOWN || list.matches(r))
            {
                return true;
            }
            if recipe.is_none()
                && let Some(br) = crate::recipebase::read(&home.join("bases"), base)
                && (br == crate::recipebase::UNKNOWN || list.matches(&br))
            {
                return true;
            }
            false
        }
    }
}

/// Whether `meta` is allowed to use the whole internet under the always-offline list, the grant
/// store, the person's "all agent environments" setting (`agent-network.json`), and (for this
/// process only) `test_setting`. A vendor-scoped grant never counts here.
fn internet_allowed_at(home: &Path, meta: &EnvMeta, test_setting: bool) -> bool {
    if always_offline_at(home, &meta.base, meta.recipe.as_deref()) {
        return false;
    }
    if !meta.agent_created {
        return true;
    }
    test_setting
        || crate::grants::agent_internet_setting(home)
        || crate::grants::Store::new(home).has_device(&meta.id, "internet")
}

/// Whether `meta` is allowed to use launcher vendor mode `vendor` under the always-offline list,
/// the grant store (scoped specifically to `vendor`), the person's "all agent environments"
/// setting (`agent-network.json`), and (for this process only) `test_setting`. A whole-internet
/// grant or another vendor's grant never counts here.
fn vendor_allowed_at(home: &Path, meta: &EnvMeta, vendor: &str, test_setting: bool) -> bool {
    if always_offline_at(home, &meta.base, meta.recipe.as_deref()) {
        return false;
    }
    if !meta.agent_created {
        return true;
    }
    test_setting
        || crate::grants::agent_internet_setting(home)
        || crate::grants::Store::new(home).has_vendor_grant(&meta.id, vendor)
}

/// The broker policy for an environment: its switches plus the person's network grants.
/// Always-offline listed environments (or when the list is unreadable) stay offline even when
/// their record, a grant, or a setting says otherwise. Agent-created environments stay offline
/// (`internet: false`) unless allowed by a grant, the person's all-agent-environments setting, or
/// this controller's test setting.
fn policy_for(home: &Path, meta: &EnvMeta, deny_hosts: Vec<String>, test_setting: bool) -> Policy {
    if always_offline_at(home, &meta.base, meta.recipe.as_deref()) {
        return Policy {
            internet: false,
            apps_off: meta.net.apps_off.clone(),
            lan: false,
            inbound: false,
            limits: meta.net.limits.clone().unwrap_or_default(),
            deny_hosts,
        };
    }
    let (lan, inbound) = crate::grants::Store::new(home).net_grants_for(&meta.id);
    let allowed = internet_allowed_at(home, meta, test_setting);
    Policy {
        internet: !meta.net.internet_off && allowed,
        apps_off: meta.net.apps_off.clone(),
        lan,
        inbound,
        limits: meta.net.limits.clone().unwrap_or_default(),
        deny_hosts,
    }
}

fn policy_path(home: &Path, env: &str) -> PathBuf {
    home.join("egress").join(env).join("policy.json")
}

/// Write an environment's policy file (0600, durable) under `home`.
fn write_policy_at(
    home: &Path,
    meta: &EnvMeta,
    deny_hosts: Vec<String>,
    test_setting: bool,
) -> Result<PathBuf> {
    let p = policy_path(home, &meta.id);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
    }
    let bytes = serde_json::to_vec_pretty(&policy_for(home, meta, deny_hosts, test_setting))
        .map_err(|e| Error::io("serialize network policy", e.into()))?;
    write_durable(&p, &bytes)?;
    Ok(p)
}

/// Hold the cross-process lock for environment `env`'s record switches and broker policy
/// (`<home>/envs/<env>.net.lock`).
///
/// Kept separate from `<home>/envs/<env>.lock` (held for a controller's lifetime while an app or
/// warm session runs, so another process such as `vmmate share revoke` or the menu-bar app can
/// still update policy while the environment is live) and from `grants::Store::locked`
/// (`sources.lock`). Never call `with_env_net_lock` recursively on the same thread or while
/// holding `sources.lock`: lock order when both are taken is always `env.net.lock` then
/// `sources.lock`.
pub(crate) fn with_env_net_lock<T>(
    home: &Path,
    env: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !crate::grants::valid_env_id(env) {
        return f();
    }
    let dir = home.join("envs");
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
    let lp = dir.join(format!("{env}.net.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lp)
        .map_err(|e| Error::io_path("open", &lp, e))?;
    // SAFETY: `file` stays open for the duration of `f` and releases the flock on drop.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(Error::io_path("lock", &lp, std::io::Error::last_os_error()));
    }
    f()
}

/// Write `meta`'s broker policy file when its egress is `"internet"`, preserving any existing
/// store sign-in deny list on data roots. Callers hold [`with_env_net_lock`].
fn write_policy_from_meta(home: &Path, meta: &EnvMeta) -> Result<()> {
    if meta.egress.as_deref() == Some("internet") {
        // the store hosts the controller decided at the last launch stay refused (no data-root
        // check here); an unreadable file on a data root refuses them (fail closed)
        let deny = match &meta.data_root {
            None => Vec::new(),
            Some(_) => std::fs::read(policy_path(home, &meta.id))
                .ok()
                .and_then(|b| serde_json::from_slice::<Policy>(&b).ok())
                .map_or_else(crate::egress::store_signin_hosts, |p| p.deny_hosts),
        };
        write_policy_at(home, meta, deny, false)?;
    }
    Ok(())
}

/// How long `network_set` waits for the broker to confirm the change.
const IN_FORCE_WAIT: Duration = Duration::from_secs(3);

/// How long the controller waits for a network broker to exit after asking it to stop (5 s).
pub(crate) fn broker_stop_wait() -> Duration {
    #[cfg(test)]
    if let Some(d) = BROKER_STOP_WAIT_OVERRIDE.with(std::cell::Cell::get) {
        return d;
    }
    Duration::from_secs(5)
}

#[cfg(test)]
thread_local! {
    static BROKER_STOP_WAIT_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn with_broker_stop_wait<T>(wait: Duration, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<Duration>);
    impl Drop for Reset {
        fn drop(&mut self) {
            BROKER_STOP_WAIT_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _reset = Reset(BROKER_STOP_WAIT_OVERRIDE.with(|c| c.replace(Some(wait))));
    f()
}

/// Inner policy rewrite for grant changes (`lan`, `inbound`, `internet`: grants.rs). Callers
/// hold [`with_env_net_lock`].
pub(crate) fn grants_changed_locked(home: &Path, env: &str) -> Result<()> {
    let p = home.join("envs").join(format!("{env}.json"));
    let Ok(bytes) = std::fs::read(&p) else {
        return Ok(());
    };
    let meta: EnvMeta = serde_json::from_slice(&bytes)
        .map_err(|e| Error::io_path("parse", &p, std::io::Error::other(e)))?;
    write_policy_from_meta(home, &meta)
}

/// The network grants of environment `env` changed (`lan`, `inbound`, `internet`: grants.rs):
/// rewrite its broker's policy file under the per-environment network lock from freshly read
/// state, which a running broker re-reads within a second, so a revoked grant ends at once and a
/// new one applies without a restart (review finding 4, 2026-10-27: the file was written only at
/// start and on `network_set`). Never uses the process-local test setting, so any controller of
/// the same home writes the same policy.
#[cfg(test)]
pub(crate) fn grants_changed(home: &Path, env: &str) -> Result<()> {
    with_env_net_lock(home, env, || grants_changed_locked(home, env))
}

/// The person's "all agent environments can use the internet" setting changed: refresh the
/// broker policy file of every agent-created internet environment under `home` under each
/// environment's network lock from freshly read state so running brokers apply the change within
/// a second.
pub(crate) fn agent_internet_setting_changed(home: &Path) {
    let Ok(rd) = std::fs::read_dir(home.join("envs")) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        if !crate::grants::valid_env_id(id) {
            continue;
        }
        let _ = with_env_net_lock(home, id, || {
            let p = home.join("envs").join(format!("{id}.json"));
            let Ok(bytes) = std::fs::read(&p) else {
                return Ok(());
            };
            let Ok(meta) = serde_json::from_slice::<EnvMeta>(&bytes) else {
                return Ok(());
            };
            if meta.agent_created {
                write_policy_from_meta(home, &meta)?;
                // Turning off the global setting also stops any live agent vendor-egress session
                // that does not hold its own per-environment vendor grant.
                if let Some(m) = meta
                    .egress
                    .as_deref()
                    .and_then(crate::egress::Mode::parse)
                    .filter(|m| m.is_vendor())
                    && !vendor_allowed_at(home, &meta, m.name(), false)
                {
                    crate::egress::stop_broker(&home.join("egress").join(id), broker_stop_wait());
                    let _ = crate::grants::stop_env_processes(home, id);
                }
            }
            Ok(())
        });
    }
}

/// The refusal for a program on the person's always-offline list: nobody turns its network on,
/// the person included; only an edit of the list changes that.
pub(crate) fn always_offline_refused(home: &Path, base: &str) -> Error {
    Error::PolicyViolation(format!(
        "base {base} is on the list of programs that always stay offline (or the list cannot be \
         read), so it gets no network, whoever asks; nothing was done. Only editing {} changes this",
        home.join(crate::alwaysoffline::FILE).display()
    ))
}

impl Runtime {
    /// Where the broker of environment `id` reads its policy (tests).
    #[cfg(test)]
    pub(crate) fn egress_policy_path(&self, id: &str) -> PathBuf {
        self.home.join("egress").join(id).join("policy.json")
    }

    /// The person's default for new environments (true unless they turned it off).
    pub fn network_default(&self) -> bool {
        std::fs::read(self.home.join(DEFAULT_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<DefaultFile>(&b).ok())
            .is_none_or(|d| d.internet)
    }

    /// A recipe base by its controller record (recipebase.rs; never the guest's files). Product
    /// safety (fix-r14): an app set up by a recipe must never update itself or contact its
    /// publisher on its own, so its environments are offline whatever the person's default.
    pub fn recipe_base(&self, base: &str) -> bool {
        self.base_recipe(base).is_some()
    }

    /// Environments made before the recipe records (fix-r14 review 2): one whose base is a
    /// recipe base gets its mark, and if its network is on it is turned off. Between net-v1
    /// (2026-10-28 14:46) and the records, the person's default could put a recipe
    /// environment online, and the record cannot tell that from an explicit `network:
    /// "internet"`, so every such environment goes offline (logged; the person can turn it on
    /// again with network_set). An environment another controller holds is left for the next
    /// start (its mark is what says it is done).
    pub(crate) fn backfill_recipe_envs(&self) {
        let Ok(rd) = std::fs::read_dir(self.envs_root()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            let Ok(meta) = self.meta(id) else {
                continue;
            };
            if meta.recipe.is_some() {
                continue;
            }
            let Some(recipe) = self.base_recipe(&meta.base) else {
                continue;
            };
            // the environment's lock for the rewrite, released after (never kept from here)
            let held = lk(&self.env_locks).contains_key(id);
            let _lock = if held {
                None
            } else {
                match crate::run::acquire_lock(&self.envs_root().join(format!("{id}.lock"))) {
                    Ok(f) => Some(f),
                    Err(_) => continue,
                }
            };
            let _ = with_env_net_lock(&self.home, id, || {
                let Ok(mut m) = self.meta(id) else {
                    return Ok(());
                };
                m.recipe = Some(recipe.clone());
                let online = m.egress.as_deref() == Some("internet") && !m.net.internet_off;
                if online {
                    m.net.internet_off = true;
                }
                let Ok(bytes) = serde_json::to_vec_pretty(&m) else {
                    return Ok(());
                };
                if write_durable(&self.meta_path(id), &bytes).is_err() {
                    return Ok(());
                }
                if online {
                    // a running broker re-reads its policy within a second and cuts the connections
                    let _ = self.write_net_policy(&m);
                    eprintln!(
                        "vmmate: environment {id} (base {}, recipe {recipe}) had the internet on; turned off (a recipe environment is offline unless the person turns it on: network_set)",
                        m.base
                    );
                }
                Ok(())
            });
        }
    }

    /// Whether a base or environment is on the person's always-offline list (or the list
    /// cannot be read, which fails closed).
    pub(crate) fn always_offline(&self, base: &str, recipe: Option<&str>) -> bool {
        if always_offline_at(&self.home, base, recipe) {
            return true;
        }
        if recipe.is_none()
            && let Some(br) = self.base_recipe(base)
        {
            return always_offline_at(&self.home, base, Some(&br));
        }
        false
    }

    /// The network an `env_create` that names none gives (default policy,
    /// 2026-10-27): the person's environments the internet unless they turned it off, an
    /// agent's none, and a recipe base's or always-offline base's none (fix-r14: an
    /// always-offline base never gets a network at all, whoever asks).
    pub fn default_network_for(&self, base: &str) -> Option<&'static str> {
        let recipe = self.base_recipe(base);
        (!self.serves_agent()
            && self.network_default()
            && recipe.is_none()
            && !self.always_offline(base, recipe.as_deref()))
        .then_some("internet")
    }

    /// Whether `meta` may use the whole internet: never for an always-offline environment,
    /// always for the person's other environments, and for an agent-created environment only
    /// with a per-environment whole-internet grant, the person's all-agent-environments setting
    /// (`agent-network.json`), or this controller's test setting (`VMMATE_AGENT_INTERNET_TEST=1`).
    pub(crate) fn internet_allowed(&self, meta: &EnvMeta) -> bool {
        !self.always_offline(&meta.base, meta.recipe.as_deref())
            && internet_allowed_at(&self.home, meta, self.agent_internet_test())
    }

    /// Whether `meta` may use launcher vendor mode `vendor`: never for an always-offline
    /// environment, always for the person's other environments, and for an agent-created
    /// environment only with a per-environment grant for that specific `vendor`, the person's
    /// all-agent-environments setting (`agent-network.json`), or this controller's test setting.
    pub(crate) fn vendor_allowed(&self, meta: &EnvMeta, vendor: &str) -> bool {
        !self.always_offline(&meta.base, meta.recipe.as_deref())
            && vendor_allowed_at(&self.home, meta, vendor, self.agent_internet_test())
    }

    /// The broker egress mode enforced at start (`with_egress` and `with_url_broker`):
    /// - an environment on the always-offline list (or when the list is unreadable) always
    ///   starts offline (`None`), even when its record, a grant, or a setting says otherwise;
    /// - an agent-made environment whose record names a vendor mode (`gog`, `epic`, `ea`,
    ///   `battlenet`, `rockstar`, `ubisoft`) without approval for that vendor starts offline
    ///   (`None`), covering older records and revoked grants;
    /// - Steam is unchanged (its input-guard rule).
    pub(crate) fn effective_egress_mode(&self, meta: &EnvMeta) -> Option<crate::egress::Mode> {
        let mode = meta
            .egress
            .as_deref()
            .and_then(crate::egress::Mode::parse)?;
        if self.always_offline(&meta.base, meta.recipe.as_deref()) {
            return None;
        }
        if mode.is_vendor() && !self.vendor_allowed(meta, mode.name()) {
            return None;
        }
        Some(mode)
    }

    /// Whether this environment's web links may ask the person without `VMMATE_URL_BROKER`: only
    /// an environment the person made whose internet is on. In this mode the broker gets no
    /// launcher profile, so each link asks and no sign-in relay starts. Never an agent's
    /// environment, a vendor mode, one on the always-offline list or one whose internet is off.
    pub(crate) fn web_links_ask(&self, meta: &EnvMeta) -> bool {
        !meta.agent_created
            && !meta.net.internet_off
            && self.effective_egress_mode(meta) == Some(crate::egress::Mode::Internet)
    }

    /// Whether this controller may act on environment `id` without filing a `"use"` request.
    ///
    /// Used by arrival and post-call hooks (such as `env_destroy`'s early `doom` and `preboot`)
    /// that must not touch a person-made environment or file a request before dispatch. Always
    /// `true` when not serving an agent; for an agent, `true` when the environment is
    /// agent-created, this controller's test setting is on, or the environment holds a `"use"`
    /// grant. The "all agent environments" internet setting (`agent-network.json`) never counts.
    /// An unreadable or missing record returns `false` so hooks fail closed.
    pub fn agent_use_allowed(&self, id: &str) -> bool {
        if !self.serves_agent() {
            return true;
        }
        let Ok(meta) = self.meta(id) else {
            return false;
        };
        meta.agent_created
            || self.agent_internet_test()
            || crate::grants::Store::new(&self.home).has_device(id, "use")
    }

    /// Gate agent actions on a person-made environment (online or offline, whatever its switches
    /// say) so an agent cannot open, change, destroy, or start programs in the person's
    /// environment without their permission.
    ///
    /// Returns `Ok(())` when not serving an agent, or the environment is agent-created, or
    /// already allowed by a per-environment `"use"` grant or this controller's test setting.
    /// The "all agent environments" internet setting (`agent-network.json`) never counts here.
    /// Otherwise files a `"use"` request and returns [`Error::NeedsGrant`] (or the store's
    /// remembered [`Error::PolicyViolation`] if the person previously said no).
    pub fn agent_may_use(&self, id: &str) -> Result<()> {
        if !self.serves_agent() {
            return Ok(());
        }
        let meta = self.meta(id)?;
        if meta.agent_created {
            return Ok(());
        }
        if self.agent_internet_test() || crate::grants::Store::new(&self.home).has_device(id, "use")
        {
            return Ok(());
        }
        let (req, created) = crate::grants::Store::new(&self.home).request_device_notifying(
            id,
            "use",
            None,
            "use your environment",
        )?;
        if created {
            let _ = crate::apps::post_agent_request(&req.id);
        }
        Err(Error::NeedsGrant(format!(
            "environment {id} is the person's; request {} was filed. \
             The person sees a question in VMMate's menu bar (or: vmmate share approve {} in a \
             terminal). Or use an environment of your own (run_windows_program without env).",
            req.id, req.id
        )))
    }

    /// The broker policy for an environment: its switches plus the person's network grants.
    pub(crate) fn net_policy(&self, meta: &EnvMeta) -> Policy {
        let deny = self.store_deny_hosts(meta);
        if self.always_offline(&meta.base, meta.recipe.as_deref()) {
            return Policy {
                internet: false,
                apps_off: meta.net.apps_off.clone(),
                lan: false,
                inbound: false,
                limits: meta.net.limits.clone().unwrap_or_default(),
                deny_hosts: deny,
            };
        }
        policy_for(&self.home, meta, deny, self.agent_internet_test())
    }

    /// The names an environment's internet broker refuses: the stores' sign-in and auth hosts
    /// when it is on a data root that may not hold account data (`refuse_account`: not listed in
    /// `account_roots`, not encrypted with ownership honoured, or not checkable now), so no store
    /// client signs in and keeps tokens there. None for an environment in the home.
    pub(crate) fn store_deny_hosts(&self, meta: &EnvMeta) -> Vec<String> {
        let Some(name) = &meta.data_root else {
            return Vec::new();
        };
        let cleared = self
            .engine
            .data_roots()
            .and_then(|dr| dr.root(name).ok())
            .is_some_and(|r| crate::dataroots::refuse_account(&r, &meta.base, true).is_ok());
        if cleared {
            Vec::new()
        } else {
            crate::egress::store_signin_hosts()
        }
    }

    /// Write the environment's policy file (0600, durable): the running broker re-reads it
    /// within a second, so a switch turned off cuts live connections at once.
    pub(crate) fn write_net_policy(&self, meta: &EnvMeta) -> Result<PathBuf> {
        let p = policy_path(&self.home, &meta.id);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
        }
        let bytes = serde_json::to_vec_pretty(&self.net_policy(meta))
            .map_err(|e| Error::io("serialize network policy", e.into()))?;
        write_durable(&p, &bytes)?;
        Ok(p)
    }

    /// The network block env_create and network_set report.
    pub(crate) fn network_view(&self, meta: &EnvMeta) -> Value {
        if self.always_offline(&meta.base, meta.recipe.as_deref()) {
            return json!({"mode": "off", "always_offline": true});
        }
        match meta.egress.as_deref() {
            Some("internet") => {
                let p = self.net_policy(meta);
                let mut v = json!({
                    "mode": "internet", "internet": p.internet, "apps_off": p.apps_off,
                    "lan": p.lan, "inbound": p.inbound, "limits": p.limits,
                    "store_signin_refused": !p.deny_hosts.is_empty(),
                    "log": self.egress_log(&meta.id),
                });
                if !self.internet_allowed(meta) {
                    v["needs_person"] = json!(true);
                } else if meta.agent_created && self.agent_internet_test() && p.internet {
                    v["allowed_by"] = json!("test setting");
                }
                v
            }
            Some(m)
                if crate::egress::Mode::parse(m).is_some_and(crate::egress::Mode::is_vendor) =>
            {
                if !self.vendor_allowed(meta, m) {
                    json!({"mode": "off", "wanted": m, "needs_person": true})
                } else {
                    let mut v = json!({"mode": m, "log": self.egress_log(&meta.id)});
                    if meta.agent_created && self.agent_internet_test() {
                        v["allowed_by"] = json!("test setting");
                    }
                    v
                }
            }
            Some(m) => json!({"mode": m, "log": self.egress_log(&meta.id)}),
            None => {
                if let Some(w) = &meta.wanted_egress {
                    let mut v = json!({"mode": "off", "wanted": w});
                    if !self.vendor_allowed(meta, w) {
                        v["needs_person"] = json!(true);
                    }
                    v
                } else {
                    json!({"mode": "off"})
                }
            }
        }
    }

    /// Waiting-for-person payload returned when an agent asks for a vendor allowlist mode without
    /// approval.
    fn waiting_for_vendor_json(
        &self,
        id: &str,
        meta: &EnvMeta,
        req: &crate::grants::Request,
        mode: crate::egress::Mode,
    ) -> Value {
        let next = format!(
            "The person sees a question in VMMate's menu bar asking to let this environment reach \
             {}'s servers (or: vmmate share approve {} in a terminal). Ask them, then call \
             network_set with {{\"env\": \"{id}\", \"internet\": true}} to put the {} network in \
             force. The environment stays offline until then.",
            mode.display_name(),
            req.id,
            mode.name()
        );
        json!({
            "env": id,
            "state": "waiting_for_person",
            "request": req.id,
            "vendor": mode.name(),
            "expires_ms": req.expires_ms,
            "network": self.network_view(meta),
            "next": next,
        })
    }

    /// File a vendor-scoped internet request for a newly created offline agent environment
    /// without ever failing `env_create` if the request store is full or unwritable.
    pub(crate) fn request_vendor_for_create(
        &self,
        id: &str,
        meta: &EnvMeta,
        mode: crate::egress::Mode,
    ) -> Value {
        let reason = format!("reach {}'s servers", mode.display_name());
        match crate::grants::Store::new(&self.home).request_device_notifying_vendor(
            id,
            "internet",
            None,
            Some(mode.name()),
            &reason,
        ) {
            Ok((req, created)) => {
                if created {
                    let _ = crate::apps::post_agent_request(&req.id);
                }
                self.waiting_for_vendor_json(id, meta, &req, mode)
            }
            Err(e) => json!({
                "env": id,
                "state": "offline",
                "vendor": mode.name(),
                "error": crate::mcp::error_json(&e),
                "network": self.network_view(meta),
                "next": format!(
                    "The environment was created offline. Ask the person to allow {}'s servers, then call network_set with {{\"env\": \"{id}\", \"internet\": true}}.",
                    mode.display_name()
                ),
            }),
        }
    }

    /// Waiting-for-person payload returned when an agent asks for internet access on an
    /// environment without approval. When `app` is `Some`, `next` explicitly notes that the
    /// person's approval covers the whole environment (every program in it, also ones added later).
    fn waiting_for_internet_json(
        &self,
        id: &str,
        meta: &EnvMeta,
        req: &crate::grants::Request,
        app: Option<&str>,
    ) -> Value {
        let next = if app.is_some() {
            format!(
                "The person sees a question in VMMate's menu bar (or: vmmate share approve {} in a terminal). Allowing it covers the whole environment (every program in it, also ones added later). Ask them, then call network_set again. The environment stays offline until then.",
                req.id
            )
        } else {
            format!(
                "The person sees a question in VMMate's menu bar (or: vmmate share approve {} in a terminal). Ask them, then call network_set again. The environment stays offline until then.",
                req.id
            )
        };
        json!({
            "env": id,
            "state": "waiting_for_person",
            "request": req.id,
            "expires_ms": req.expires_ms,
            "network": self.network_view(meta),
            "next": next,
        })
    }

    /// File an internet request for a newly created offline agent environment without ever
    /// failing `env_create` if the request store is full or unwritable.
    pub(crate) fn request_internet_for_create(&self, id: &str, meta: &EnvMeta) -> Value {
        match crate::grants::Store::new(&self.home).request_device_notifying(
            id,
            "internet",
            None,
            "use the internet",
        ) {
            Ok((req, created)) => {
                if created {
                    let _ = crate::apps::post_agent_request(&req.id);
                }
                self.waiting_for_internet_json(id, meta, &req, None)
            }
            Err(e) => json!({
                "env": id,
                "state": "offline",
                "error": crate::mcp::error_json(&e),
                "network": self.network_view(meta),
                "next": "The environment was created offline. Ask the person to allow internet access, then call network_set.",
            }),
        }
    }

    /// `network_set`: the internet switch of an environment, or of one app in it, or (no
    /// environment) the person's default for new environments.
    ///
    /// - Turning the internet on for an environment created offline makes it an `internet`
    ///   environment; its apps get the broker at their next start (`restart_needed`).
    /// - Turning it off is always allowed: the broker cuts live connections, and the call
    ///   answers once it has (finding 177; `in_force: false` if that took over 3 s).
    /// - An agent may switch only environments it created (`EnvMeta::agent_created`), never
    ///   turn back on what the person turned off (`NetSwitches::person_off`,
    ///   `person_apps_off`), and never turn the internet on (whole environment or one app)
    ///   without the person's approval (grant, all-agent-environments setting, or test
    ///   setting): without approval nothing changes, a request is filed, and the call returns
    ///   `waiting_for_person`.
    /// - The person's own `network_set` with `internet: true` on an agent-created environment
    ///   records the `"internet"` grant (`via: "the person"`), and `internet: false` removes
    ///   the grant and sets `person_off`.
    /// - The read-check-modify-write of the environment record and broker policy runs under
    ///   [`with_env_net_lock`] so an agent call that started earlier can never overwrite the
    ///   person's off or race a grant/setting policy rewrite.
    pub fn network_set(
        &self,
        env: Option<&str>,
        internet: bool,
        app: Option<&str>,
    ) -> Result<Value> {
        let Some(id) = env else {
            if app.is_some() {
                return Err(Error::InvalidArgument("app needs env".into()));
            }
            if self.serves_agent() {
                return Err(Error::PolicyViolation(
                    "the default for new environments is the person's setting (the status-bar app or `vmmate call network_set`)".into(),
                ));
            }
            let bytes = serde_json::to_vec_pretty(&DefaultFile { internet })
                .map_err(|e| Error::io("serialize", e.into()))?;
            write_durable(&self.home.join(DEFAULT_FILE), &bytes)?;
            return Ok(json!({"default_internet": internet}));
        };
        let agent = self.serves_agent();
        let key = app.map(app_key).transpose()?;
        enum Outcome {
            NeedRequest {
                meta: EnvMeta,
                reason: String,
            },
            NeedVendorRequest {
                meta: EnvMeta,
                mode: crate::egress::Mode,
            },
            Unchanged(EnvMeta),
            Changed {
                meta: EnvMeta,
                restart_needed: bool,
            },
            ChangedVendor {
                meta: EnvMeta,
                mode: crate::egress::Mode,
                restart_needed: bool,
            },
        }
        let outcome = with_env_net_lock(&self.home, id, || -> Result<Outcome> {
            let mut meta = self.meta(id)?;
            if internet && self.always_offline(&meta.base, meta.recipe.as_deref()) {
                return Err(always_offline_refused(&self.home, &meta.base));
            }
            if agent && !meta.agent_created {
                return Err(Error::PolicyViolation(
                    "an agent switches the network of environments it created only; this one is the person's (they switch it in the status-bar app or with `vmmate call network_set`)".into(),
                ));
            }
            match meta.egress.as_deref() {
                Some("steam") => {
                    return Err(Error::InvalidArgument(
                        "the Steam environment's network is its allowlist (docs/designs/steam.md); it has no internet switch".into(),
                    ));
                }
                // A launcher vendor's allowlist environment is fixed to it, except an agent whose
                // vendor grant is missing or revoked may still file a vendor request via
                // network_set {internet: true}.
                Some(m)
                    if crate::egress::Mode::parse(m)
                        .is_some_and(crate::egress::Mode::is_vendor) =>
                {
                    let mode = crate::egress::Mode::parse(m).unwrap_or(crate::egress::Mode::Gog);
                    if agent && internet && key.is_none() && !self.vendor_allowed(&meta, m) {
                        if meta.net.person_off {
                            return Err(Error::PolicyViolation(
                                "the person turned this off; only they can turn it back on".into(),
                            ));
                        }
                        return Ok(Outcome::NeedVendorRequest { meta, mode });
                    }
                    return Err(Error::InvalidArgument(format!(
                        "this environment's network is the {m} vendor allowlist; it has no internet switch"
                    )));
                }
                None if meta
                    .wanted_egress
                    .as_deref()
                    .and_then(crate::egress::Mode::parse)
                    .is_some_and(crate::egress::Mode::is_vendor) =>
                {
                    let w = meta.wanted_egress.clone().unwrap_or_default();
                    let mode = crate::egress::Mode::parse(&w).unwrap_or(crate::egress::Mode::Gog);
                    if key.is_some() {
                        return Err(Error::InvalidArgument(format!(
                            "this environment's wanted network is the {w} vendor allowlist; it has no per-app internet switch"
                        )));
                    }
                    if !internet {
                        if !agent && !meta.net.person_off {
                            meta.net.person_off = true;
                            let bytes = serde_json::to_vec_pretty(&meta)
                                .map_err(|e| Error::io("serialize env", e.into()))?;
                            write_durable(&self.meta_path(id), &bytes)?;
                        }
                        return Ok(Outcome::Unchanged(meta));
                    }
                    if agent {
                        if meta.net.person_off {
                            return Err(Error::PolicyViolation(
                                "the person turned this off; only they can turn it back on".into(),
                            ));
                        }
                        if !self.vendor_allowed(&meta, &w) {
                            return Ok(Outcome::NeedVendorRequest { meta, mode });
                        }
                    } else if meta.agent_created {
                        crate::grants::Store::new(&self.home).add_device_without_net_sync_vendor(
                            id,
                            "internet",
                            None,
                            Some(&w),
                            "the person",
                        )?;
                        meta.net.person_off = false;
                    }
                    meta.egress = Some(w);
                    meta.wanted_egress = None;
                    let restart_needed = lk(&self.live).contains_key(id);
                    let bytes = serde_json::to_vec_pretty(&meta)
                        .map_err(|e| Error::io("serialize env", e.into()))?;
                    write_durable(&self.meta_path(id), &bytes)?;
                    return Ok(Outcome::ChangedVendor {
                        meta,
                        mode,
                        restart_needed,
                    });
                }
                _ => {}
            }
            if agent && internet {
                let person = match &key {
                    Some(k) => meta.net.person_apps_off.contains(k),
                    None => meta.net.person_off,
                };
                if person {
                    return Err(Error::PolicyViolation(
                        "the person turned this off; only they can turn it back on".into(),
                    ));
                }
                if !self.internet_allowed(&meta) {
                    if meta.egress.as_deref() == Some("internet") {
                        // Rewrite any stale policy (e.g. from a prior test-setting controller) so
                        // a running broker enforces offline right away.
                        let _ = self.write_net_policy(&meta);
                    }
                    let reason = match &key {
                        Some(k) => format!("allow {k} to use the internet"),
                        None => "use the internet".to_string(),
                    };
                    return Ok(Outcome::NeedRequest { meta, reason });
                }
            }
            if !agent && meta.agent_created {
                if internet && (key.is_none() || !meta.net.internet_off) {
                    crate::grants::Store::new(&self.home).add_device_without_net_sync(
                        id,
                        "internet",
                        None,
                        "the person",
                    )?;
                } else if !internet && key.is_none() {
                    crate::grants::Store::new(&self.home).remove_device(id, "internet")?;
                }
            }
            let mut restart_needed = false;
            match meta.egress.as_deref() {
                Some("internet") => {}
                _ if !internet => {
                    // an offline environment stays offline; the person's word is kept, so an
                    // agent cannot turn it on later
                    if !agent && key.is_none() && !meta.net.person_off {
                        meta.net.person_off = true;
                        let bytes = serde_json::to_vec_pretty(&meta)
                            .map_err(|e| Error::io("serialize env", e.into()))?;
                        write_durable(&self.meta_path(id), &bytes)?;
                    }
                    return Ok(Outcome::Unchanged(meta));
                }
                _ => {
                    meta.egress = Some("internet".into());
                    restart_needed = lk(&self.live).contains_key(id);
                }
            }
            match &key {
                Some(k) => {
                    meta.net.apps_off.retain(|x| x != k);
                    if !agent {
                        meta.net.person_apps_off.retain(|x| x != k);
                    }
                    if !internet {
                        if meta.net.apps_off.len() >= 256 {
                            return Err(Error::InvalidArgument("256 apps are off already".into()));
                        }
                        if !agent {
                            meta.net.person_apps_off.push(k.clone());
                        }
                        meta.net.apps_off.push(k.clone());
                    }
                    // an app turned on in an environment that is off: the environment's switch wins
                }
                None => {
                    meta.net.internet_off = !internet;
                    if !agent {
                        meta.net.person_off = !internet;
                    }
                }
            }
            let bytes = serde_json::to_vec_pretty(&meta)
                .map_err(|e| Error::io("serialize env", e.into()))?;
            write_durable(&self.meta_path(id), &bytes)?;
            self.write_net_policy(&meta)?;
            Ok(Outcome::Changed {
                meta,
                restart_needed,
            })
        })?;
        match outcome {
            Outcome::NeedRequest { meta, reason } => {
                let (req, created) = crate::grants::Store::new(&self.home)
                    .request_device_notifying(id, "internet", None, &reason)?;
                if created {
                    let _ = crate::apps::post_agent_request(&req.id);
                }
                Ok(self.waiting_for_internet_json(id, &meta, &req, key.as_deref()))
            }
            Outcome::NeedVendorRequest { meta, mode } => {
                let reason = format!("reach {}'s servers", mode.display_name());
                let (req, created) = crate::grants::Store::new(&self.home)
                    .request_device_notifying_vendor(
                        id,
                        "internet",
                        None,
                        Some(mode.name()),
                        &reason,
                    )?;
                if created {
                    let _ = crate::apps::post_agent_request(&req.id);
                }
                Ok(self.waiting_for_vendor_json(id, &meta, &req, mode))
            }
            Outcome::Unchanged(meta) => {
                Ok(json!({"env": id, "network": self.network_view(&meta), "changed": false}))
            }
            Outcome::ChangedVendor {
                meta,
                mode,
                restart_needed,
            } => {
                let mut v = json!({
                    "env": id,
                    "network": self.network_view(&meta),
                    "egress": {"mode": mode.name(), "log": self.egress_log(id), "allow": mode.hosts()},
                    "changed": true,
                });
                if meta.agent_created && self.agent_internet_test() {
                    v["allowed_by"] = json!("test setting");
                }
                if restart_needed {
                    v["restart_needed"] = json!(true);
                    v["note"] = json!(format!(
                        "the environment was offline when it started: its apps get {}'s network after `stop` and the next run or launch",
                        mode.display_name()
                    ));
                }
                Ok(v)
            }
            Outcome::Changed {
                meta,
                restart_needed,
            } => {
                let mut v =
                    json!({"env": id, "network": self.network_view(&meta), "changed": true});
                if meta.agent_created && self.agent_internet_test() && internet {
                    v["allowed_by"] = json!("test setting");
                }
                // outside the lock: a grant that changes meanwhile must not wait for the broker;
                // before the next check, so a broker that dies meanwhile is seen there
                if !crate::egress::policy_in_force(&self.egress_dir(id), IN_FORCE_WAIT) {
                    v["in_force"] = json!(false);
                    v["note"] = json!(
                        "saved, but the environment's network helper has not confirmed the change yet; it normally does within a second. `stop` ends the environment's connections for certain"
                    );
                }
                // a broker that died cannot apply the switch to what it handed over: the
                // environment stops instead (security review 1)
                if self.broker_died_stop(id).is_some() {
                    v["stopped"] = self.end_sessions(id, "network broker ended unexpectedly");
                    v["broker"] = json!("ended unexpectedly: the environment was stopped");
                }
                if restart_needed {
                    v["restart_needed"] = json!(true);
                    v["note"] = json!(
                        "the environment was offline when it started: its apps get the internet after `stop` and the next run or launch"
                    );
                }
                Ok(v)
            }
        }
    }

    /// The directory of environment `id`'s broker (log, policy, lock, state).
    pub(crate) fn egress_dir(&self, id: &str) -> PathBuf {
        self.home.join("egress").join(id)
    }

    /// Security review 1 (2026-10-28): an internet broker that ended without its stop (a
    /// crash, a kill) left the connections it handed over open in the environment, where no
    /// switch reaches them. Its processes are stopped (Ok(Some(n)): how many), so nothing
    /// outlives the switches; Ok(None) when the broker is fine.
    pub(crate) fn broker_died_stop(&self, id: &str) -> Option<usize> {
        let dir = self.egress_dir(id);
        if crate::egress::broker_state(&dir) != crate::egress::BrokerState::Died {
            return None;
        }
        let n = crate::grants::stop_env_processes(&self.home, id);
        crate::egress::broker_died_handled(&dir);
        eprintln!(
            "vmmate: environment {id}: its network broker ended unexpectedly; stopped {n} process(es) that could hold connections out of the switches' reach"
        );
        Some(n)
    }

    /// At a start in an internet environment: a broker that died while processes ran stops
    /// them first, and this start fails (the caller's view of the environment is stale); the
    /// next start gets a new broker.
    pub(crate) fn stop_if_broker_died(&self, id: &str) -> Result<()> {
        match self.broker_died_stop(id) {
            Some(n) if n > 0 => Err(Error::Busy(format!(
                "environment {id}: its network broker ended unexpectedly, so its {n} process(es) were stopped (connections it handed over could no longer be cut); start the app again"
            ))),
            _ => Ok(()),
        }
    }

    /// `network_log`: the environment's last connections and a per-app summary (bytes, flows,
    /// refusals) from its broker's log.
    pub fn network_log(&self, id: &str, lines: usize) -> Result<Value> {
        let meta = self.meta(id)?;
        let path = self.egress_log(&meta.id);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let all: Vec<Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();
        let mut apps: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
        for v in &all {
            let ev = v["event"].as_str().unwrap_or("");
            if !matches!(ev, "tcp" | "udp" | "udp_open" | "dns" | "refused") {
                continue;
            }
            let app = v["app"].as_str().unwrap_or("?").to_string();
            let e = apps.entry(app).or_insert_with(|| {
                json!({"tcp": 0, "udp_flows": 0, "dns": 0, "refused": 0, "bytes_out": 0, "bytes_in": 0})
            });
            // a UDP flow counts when it opens; its bytes arrive with its end line ("udp")
            let key = match ev {
                "tcp" => Some("tcp"),
                "udp_open" => Some("udp_flows"),
                "dns" => Some("dns"),
                "refused" => Some("refused"),
                _ => None,
            };
            if let Some(key) = key {
                e[key] = json!(e[key].as_u64().unwrap_or(0) + 1);
            }
            for b in ["bytes_out", "bytes_in"] {
                e[b] = json!(e[b].as_u64().unwrap_or(0) + v[b].as_u64().unwrap_or(0));
            }
        }
        let n = lines.clamp(1, 500);
        let tail: Vec<&Value> = all
            .iter()
            .rev()
            .take(n)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Ok(json!({
            "env": id, "network": self.network_view(&meta), "log": path,
            "apps": apps, "last": tail,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{NoEngine, open_fake, orphan_home, test_runtime};
    use super::*;

    /// Security review 1 (2026-10-28): a broker that ended without its stop (its lock free,
    /// its state still "running") is found at the next switch and at the next start: the
    /// environment is stopped, and the state is settled so it happens once.
    #[test]
    fn a_dead_broker_stops_the_environment_at_the_next_switch() {
        use crate::egress::{BrokerState, LOCK_NAME, STATE_NAME, broker_state};
        let (rt, id, _dir, _root) = test_runtime("net-dead");
        let mut meta = rt.meta(&id).unwrap();
        meta.egress = Some("internet".into());
        std::fs::write(rt.meta_path(&id), serde_json::to_vec(&meta).unwrap()).unwrap();
        let d = rt.egress_dir(&id);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(broker_state(&d), BrokerState::Never);
        // a running broker: nothing happens
        std::fs::write(d.join(STATE_NAME), "running").unwrap();
        let held = std::fs::File::create(d.join(LOCK_NAME)).unwrap();
        // SAFETY: flock on our own file.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(broker_state(&d), BrokerState::Running);
        let v = rt.network_set(Some(&id), false, None).unwrap();
        assert!(v.get("broker").is_none(), "{v}");
        // it died: the switch stops the environment (the broker's process ends with its lock; in
        // this one a sibling test's fork may share `held`)
        crate::lockfile::release(held);
        assert_eq!(broker_state(&d), BrokerState::Died);
        let v = rt.network_set(Some(&id), true, None).unwrap();
        assert!(v["broker"].as_str().unwrap().contains("stopped"), "{v}");
        assert!(v.get("stopped").is_some(), "{v}");
        assert_eq!(broker_state(&d), BrokerState::Stopped);
        let v = rt.network_set(Some(&id), false, None).unwrap();
        assert!(v.get("broker").is_none(), "once: {v}");
        // at a start: with no process left there is nothing to stop and the start goes on
        std::fs::write(d.join(STATE_NAME), "running").unwrap();
        rt.stop_if_broker_died(&id).unwrap();
        assert_eq!(broker_state(&d), BrokerState::Stopped);
    }

    /// Finding 177: `network_set` answers once the running broker has the new switch in force,
    /// not up to a second later.
    #[test]
    fn the_switch_is_in_force_before_the_answer() {
        let (rt, id, _dir, root) = test_runtime("net-now");
        let mut meta = rt.meta(&id).unwrap();
        meta.egress = Some("internet".into());
        std::fs::write(rt.meta_path(&id), serde_json::to_vec(&meta).unwrap()).unwrap();
        rt.write_net_policy(&meta).unwrap();
        // a socket path is short
        let server = PathBuf::from(format!("/tmp/vmm-now-{}", std::process::id()));
        std::fs::create_dir_all(&server).unwrap();
        let d = rt.egress_dir(&id);
        assert!(crate::egress::serve_for_test(&d, &server, &root));
        let ask = || {
            use std::io::{Read, Write};
            let sock = server.join(crate::egress::SOCKET_NAME);
            let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
            s.write_all(b"U 4 5000 a.exe\n").unwrap();
            let mut r = String::new();
            s.read_to_string(&mut r).unwrap();
            r
        };
        let policies = || {
            let log = std::fs::read_to_string(d.join("egress.jsonl")).unwrap();
            log.matches("\"event\":\"policy\"").count()
        };
        for (n, on) in [false, true, false].into_iter().enumerate() {
            let v = rt.network_set(Some(&id), on, None).unwrap();
            assert!(v.get("in_force").is_none(), "{v}");
            assert_eq!(policies(), n + 1, "answered before the broker had it");
            assert_eq!(ask().contains("internet off"), !on);
        }
        assert!(crate::egress::stop_broker(&d, Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(&server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review finding 3 + person-approval rule: an agent switches only environments it created,
    /// cannot turn the internet on without the person's approval, and never turns back on what
    /// the person turned off.
    #[test]
    fn agents_switch_only_their_own_and_never_override_the_person() {
        let (person, id, _dir, root) = test_runtime("net-own");
        let agent = Runtime::open(
            person.home().to_path_buf(),
            Box::new(NoEngine(root.join("engine"))),
            Helpers::default(),
        )
        .unwrap();
        agent.serve_agent();
        // the person's environment: no switch for the agent, either way
        assert!(matches!(
            agent.network_set(Some(&id), false, None),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            agent.network_set(Some(&id), true, Some("a.exe")),
            Err(Error::PolicyViolation(_))
        ));
        // an environment the agent created: turning off is always allowed; turning on without a
        // grant leaves it offline and files a request
        let mut meta = person.meta(&id).unwrap();
        meta.agent_created = true;
        meta.egress = Some("internet".into());
        std::fs::write(person.meta_path(&id), serde_json::to_vec(&meta).unwrap()).unwrap();
        agent.network_set(Some(&id), false, None).unwrap();
        let wait = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(wait["state"], "waiting_for_person", "{wait}");
        assert!(person.meta(&id).unwrap().net.internet_off);
        // once the person grants it, the agent may switch it off and back on
        let req_id = wait["request"].as_str().unwrap().to_string();
        crate::grants::Store::new(person.home())
            .approve(&req_id)
            .unwrap();
        agent.network_set(Some(&id), true, None).unwrap();
        assert!(!person.meta(&id).unwrap().net.internet_off);
        agent.network_set(Some(&id), false, None).unwrap();
        agent.network_set(Some(&id), true, None).unwrap();
        assert!(!person.meta(&id).unwrap().net.internet_off);
        // the person turns it off: grant removed and person_off set; the agent cannot turn it
        // on, but may keep it off
        person.network_set(Some(&id), false, None).unwrap();
        assert!(!crate::grants::Store::new(person.home()).has_device(&id, "internet"));
        assert!(matches!(
            agent.network_set(Some(&id), true, None),
            Err(Error::PolicyViolation(_))
        ));
        assert!(person.meta(&id).unwrap().net.internet_off);
        agent.network_set(Some(&id), false, None).unwrap();
        // the person turning it on records the grant (via "the person") and clears person_off
        person.network_set(Some(&id), true, None).unwrap();
        let grant = crate::grants::Store::new(person.home())
            .devices()
            .unwrap()
            .into_iter()
            .find(|d| d.env == id && d.kind == "internet")
            .unwrap();
        assert_eq!(grant.via, "the person");
        person
            .network_set(Some(&id), false, Some("Game.exe"))
            .unwrap();
        assert!(matches!(
            agent.network_set(Some(&id), true, Some("game.exe")),
            Err(Error::PolicyViolation(_))
        ));
        agent
            .network_set(Some(&id), false, Some("other.exe"))
            .unwrap();
        agent
            .network_set(Some(&id), true, Some("other.exe"))
            .unwrap();
        // the person turning it on again releases it
        person
            .network_set(Some(&id), true, Some("game.exe"))
            .unwrap();
        agent
            .network_set(Some(&id), false, Some("game.exe"))
            .unwrap();
        agent
            .network_set(Some(&id), true, Some("game.exe"))
            .unwrap();
        let policy: Policy =
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&id)).unwrap())
                .unwrap();
        assert!(policy.internet && policy.apps_off.is_empty(), "{policy:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review finding 4: granting or revoking the LAN or inbound grant rewrites a running
    /// broker's policy file at once.
    #[test]
    fn network_grants_reach_the_policy_file() {
        let (rt, id, _dir, root) = test_runtime("net-grant");
        let mut meta = rt.meta(&id).unwrap();
        meta.egress = Some("internet".into());
        std::fs::write(rt.meta_path(&id), serde_json::to_vec(&meta).unwrap()).unwrap();
        rt.write_net_policy(&meta).unwrap();
        let read = || -> Policy {
            serde_json::from_slice(&std::fs::read(rt.egress_policy_path(&id)).unwrap()).unwrap()
        };
        assert!(!read().lan && !read().inbound);
        let store = crate::grants::Store::new(rt.home());
        let lan = store.add_device(&id, "lan", None, "test").unwrap();
        let inbound = store.add_device(&id, "inbound", None, "test").unwrap();
        assert!(read().lan && read().inbound);
        store.revoke_any(&lan.id).unwrap();
        assert!(!read().lan && read().inbound);
        store.revoke_any(&inbound.id).unwrap();
        assert!(!read().inbound);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn app_keys() {
        assert_eq!(app_key("Firefox.exe").unwrap(), "firefox.exe");
        assert_eq!(
            app_key("C:\\Program Files\\Mozilla Firefox\\firefox.exe").unwrap(),
            "firefox.exe"
        );
        assert!(app_key("").is_err());
        assert!(app_key("bad name.exe").is_err());
    }

    #[test]
    fn agent_env_create_and_network_set_stay_offline_and_file_one_request() {
        let (root, _) = orphan_home("agent-inet-req");
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        // env_create with network:"internet" creates the env offline and files one request.
        let created = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": "b", "services": "wine", "network": "internet"}),
        )
        .unwrap()
        .json;
        let id = created["env"].as_str().unwrap().to_string();
        assert_eq!(created["network"]["mode"], "off", "{created}");
        assert_eq!(agent.meta(&id).unwrap().egress, None);
        assert_eq!(created["internet"]["state"], "waiting_for_person");
        let req_id = created["internet"]["request"].as_str().unwrap().to_string();
        assert!(created["internet"]["expires_ms"].as_u64().is_some());
        assert!(
            created["internet"]["next"]
                .as_str()
                .unwrap()
                .contains("VMMate's menu bar")
        );
        assert_eq!(store.requests().unwrap().len(), 1);

        // Repeat network_set returns the exact same request and leaves the env offline.
        let rep = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(rep["state"], "waiting_for_person", "{rep}");
        assert_eq!(rep["request"], req_id);
        assert_eq!(store.requests().unwrap().len(), 1);
        assert_eq!(agent.meta(&id).unwrap().egress, None);

        // Per-app switch cannot bypass approval either.
        let per_app = agent
            .network_set(Some(&id), true, Some("curl.exe"))
            .unwrap();
        assert_eq!(per_app["state"], "waiting_for_person", "{per_app}");
        assert_eq!(per_app["request"], req_id);
        assert_eq!(agent.meta(&id).unwrap().egress, None);

        // Approve adds the grant and leaves the environment offline until the next network_set.
        store.approve(&req_id).unwrap();
        assert!(store.has_device(&id, "internet"));
        assert_eq!(agent.meta(&id).unwrap().egress, None);

        // Next network_set turns internet on and writes policy.internet == true.
        let on = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(on["changed"], true);
        assert_eq!(on["network"]["mode"], "internet");
        assert_eq!(on["network"]["internet"], true);
        let read_policy = || -> Policy {
            serde_json::from_slice(&std::fs::read(agent.egress_policy_path(&id)).unwrap()).unwrap()
        };
        assert!(read_policy().internet);

        // Revoking via share_revoke turns policy.internet off at once.
        let dev_id = store
            .devices()
            .unwrap()
            .into_iter()
            .find(|d| d.env == id && d.kind == "internet")
            .unwrap()
            .id;
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": dev_id})).unwrap();
        assert!(!read_policy().internet);
        let view = agent.network_view(&agent.meta(&id).unwrap());
        assert_eq!(view["internet"], false);
        assert_eq!(view["needs_person"], true);

        // Per-app switch on the now-ungranted internet env still stays offline, asks again
        // naming the app in the reason, and tells the agent approval covers the whole env.
        let after_rev = agent
            .network_set(Some(&id), true, Some("curl.exe"))
            .unwrap();
        assert_eq!(after_rev["state"], "waiting_for_person", "{after_rev}");
        assert!(
            after_rev["next"]
                .as_str()
                .unwrap()
                .contains("whole environment"),
            "{after_rev}"
        );
        let reqs_after = store.requests().unwrap();
        assert_eq!(reqs_after.len(), 1);
        assert!(
            reqs_after[0].reason.contains("curl.exe"),
            "{}",
            reqs_after[0].reason
        );
        assert!(!read_policy().internet);

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn denied_internet_request_is_refused_and_remembered() {
        let (root, _) = orphan_home("agent-inet-deny");
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        let created = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let id = created["env"].as_str().unwrap().to_string();
        let wait = agent.network_set(Some(&id), true, None).unwrap();
        let req_id = wait["request"].as_str().unwrap().to_string();
        store.deny(&req_id).unwrap();

        // Both env-wide and per-app attempts are refused without filing a new request.
        assert!(matches!(
            agent.network_set(Some(&id), true, None),
            Err(Error::PolicyViolation(m)) if m.contains("the person said no")
        ));
        assert!(matches!(
            agent.network_set(Some(&id), true, Some("app.exe")),
            Err(Error::PolicyViolation(_))
        ));
        assert!(store.requests().unwrap().is_empty());
        // Turning off is always allowed.
        agent.network_set(Some(&id), false, None).unwrap();

        drop(agent);
        // The person's network_set records the grant, clears the denial, and turns it on.
        let person = open_fake(&root);
        let res = person.network_set(Some(&id), true, None).unwrap();
        assert_eq!(res["network"]["internet"], true);
        assert!(store.has_device(&id, "internet"));
        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn old_agent_internet_record_without_grant_is_offline_in_policy() {
        let (person, id, _dir, root) = test_runtime("agent-inet-old");
        let mut meta = person.meta(&id).unwrap();
        meta.agent_created = true;
        meta.egress = Some("internet".into());
        meta.net.internet_off = false;
        std::fs::write(person.meta_path(&id), serde_json::to_vec(&meta).unwrap()).unwrap();

        assert!(!person.net_policy(&meta).internet);
        person.write_net_policy(&meta).unwrap();
        let read_policy = || -> Policy {
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&id)).unwrap()).unwrap()
        };
        assert!(!read_policy().internet);
        let view = person.network_view(&meta);
        assert_eq!(view["internet"], false);
        assert_eq!(view["needs_person"], true);

        // Policy rewritten by another controller of the same home (grants_changed) agrees.
        grants_changed(person.home(), &id).unwrap();
        assert!(!read_policy().internet);

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_internet_global_setting_and_test_setting() {
        let (root, _) = orphan_home("agent-inet-settings");
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        // Global setting on allows agent env_create online without a per-env grant.
        crate::grants::set_agent_internet_setting(agent.home(), true).unwrap();
        let v1 = agent
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap();
        let id1 = v1["env"].as_str().unwrap().to_string();
        assert_eq!(v1["network"]["mode"], "internet");
        assert_eq!(v1["network"]["internet"], true);
        assert!(v1.get("internet").is_none());
        let read_pol = |env: &str| -> Policy {
            serde_json::from_slice(&std::fs::read(agent.egress_policy_path(env)).unwrap()).unwrap()
        };
        assert!(read_pol(&id1).internet);

        // Turning global setting off rewrites policy to off immediately.
        crate::grants::set_agent_internet_setting(agent.home(), false).unwrap();
        assert!(!read_pol(&id1).internet);
        assert_eq!(
            agent.network_view(&agent.meta(&id1).unwrap())["needs_person"],
            true
        );

        // Test setting allows this controller without a person and marks results.
        agent.set_agent_internet_test(true);
        let v2 = agent
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap();
        let id2 = v2["env"].as_str().unwrap().to_string();
        assert_eq!(v2["network"]["internet"], true);
        assert_eq!(v2["allowed_by"], "test setting");
        assert_eq!(v2["network"]["allowed_by"], "test setting");
        assert!(read_pol(&id2).internet);
        let set_v = agent.network_set(Some(&id2), true, None).unwrap();
        assert_eq!(set_v["allowed_by"], "test setting");
        assert!(store.requests().unwrap().is_empty());

        // Test setting never reaches a sandboxed child environment.
        let sp = crate::policy::ConfinedSpawner::new(&crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: agent.meta(&id2).unwrap().dir,
            server_dir: root.join("srv"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: vec![],
        })
        .unwrap();
        let vname = vmmate_switches::AGENT_INTERNET_TEST.vmmate_name();
        let cenv = sp.child_env(&[(vname.as_str(), std::ffi::OsStr::new("1"))]);
        assert!(
            !cenv
                .iter()
                .any(|(k, _)| k.to_str().is_some_and(is_agent_internet_test_var)),
            "test setting leaked into child_env: {cenv:?}"
        );
        drop(agent);

        // A controller without the test setting rewrites policy to off when it next uses the env.
        let next = open_fake(&root);
        next.serve_agent();
        next.set_agent_internet_test(false);
        assert!(!next.net_policy(&next.meta(&id2).unwrap()).internet);
        let wait = next.network_set(Some(&id2), true, None).unwrap();
        assert_eq!(wait["state"], "waiting_for_person", "{wait}");
        let pol: Policy =
            serde_json::from_slice(&std::fs::read(next.egress_policy_path(&id2)).unwrap()).unwrap();
        assert!(!pol.internet);
        drop(next);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn share_request_internet_use_lan_and_inbound_rules() {
        let (root, _) = orphan_home("agent-inet-mcp");
        let person = open_fake(&root);
        let pv_off = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let p_off = pv_off["env"].as_str().unwrap().to_string();
        let pv_on = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap();
        let p_on = pv_on["env"].as_str().unwrap().to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let av = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let a_id = av["env"].as_str().unwrap().to_string();

        // Kind "internet" is for agent-made environments only: person's offline AND online envs
        // are both refused with PolicyViolation.
        for p_env in [&p_off, &p_on] {
            let err = crate::mcp::dispatch(
                &agent,
                "share_request",
                &json!({"kind": "internet", "env": p_env, "reason": "need internet"}),
            )
            .err()
            .expect("the person's environment is refused for kind internet");
            assert!(matches!(err, Error::PolicyViolation(_)), "{p_env}: {err}");
        }

        // Kind "use" is for the person's environments (online or offline); agent-made is
        // InvalidArgument (not needed).
        for p_env in [&p_off, &p_on] {
            let p_ok = crate::mcp::dispatch(
                &agent,
                "share_request",
                &json!({"kind": "use", "env": p_env, "reason": "use your env"}),
            )
            .unwrap()
            .json;
            assert_eq!(p_ok["kind"], "use");
            assert_eq!(p_ok["state"], "pending");
        }
        let err_use_agent = crate::mcp::dispatch(
            &agent,
            "share_request",
            &json!({"kind": "use", "env": a_id, "reason": "not needed"}),
        )
        .err()
        .expect("agent-made env refuses kind use");
        assert!(
            matches!(err_use_agent, Error::InvalidArgument(_)),
            "{err_use_agent}"
        );

        let ok = crate::mcp::dispatch(
            &agent,
            "share_request",
            &json!({"kind": "internet", "env": a_id, "reason": "need internet"}),
        )
        .unwrap()
        .json;
        assert_eq!(ok["kind"], "internet");
        assert_eq!(ok["state"], "pending");

        // Kinds "lan" and "inbound" work via share_request (terminal approval, like microphone).
        for kind in ["lan", "inbound"] {
            let net_req = crate::mcp::dispatch(
                &agent,
                "share_request",
                &json!({"kind": kind, "env": a_id, "reason": format!("need {kind}")}),
            )
            .unwrap()
            .json;
            assert_eq!(net_req["kind"], kind);
            assert_eq!(net_req["state"], "pending");
        }

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_may_use_gates_persons_envs_independently_of_internet() {
        let (root, _) = orphan_home("agent-may-use");
        let person = open_fake(&root);
        let p_on = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let p_off = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        // Person itself is always allowed.
        assert!(person.agent_use_allowed(&p_on));
        person.agent_may_use(&p_on).unwrap();
        // Person's network_set never writes or removes an internet or use grant on their own env.
        person.network_set(Some(&p_on), true, None).unwrap();
        let store = crate::grants::Store::new(person.home());
        assert!(!store.has_device(&p_on, "internet"));
        assert!(!store.has_device(&p_on, "use"));
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_on = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();

        // Agent-created env passes without filing any request.
        assert!(agent.agent_use_allowed(&a_on));
        agent.agent_may_use(&a_on).unwrap();
        assert!(store.requests().unwrap().is_empty());

        // Missing or unreadable environment record: not allowed (no request filed) and NotFound.
        assert!(!agent.agent_use_allowed("deadbeefdeadbeef"));
        assert!(matches!(
            agent.agent_may_use("deadbeefdeadbeef"),
            Err(Error::NotFound(_))
        ));
        assert!(store.requests().unwrap().is_empty());

        // Both online AND offline person envs are refused without a "use" grant.
        assert!(!agent.agent_use_allowed(&p_on));
        assert!(!agent.agent_use_allowed(&p_off));

        // The "all agent environments" internet setting does NOT allow using a person's env.
        crate::grants::set_agent_internet_setting(agent.home(), true).unwrap();
        assert!(!agent.agent_use_allowed(&p_on));
        assert!(matches!(
            agent.agent_may_use(&p_on),
            Err(Error::NeedsGrant(_))
        ));
        let e_disp = crate::mcp::dispatch(&agent, "run", &json!({"env": p_on, "exe": "C:\\a.exe"}))
            .err()
            .expect("all-agent-environments setting must not unlock person's online env");
        assert!(matches!(e_disp, Error::NeedsGrant(_)), "{e_disp}");
        crate::grants::set_agent_internet_setting(agent.home(), false).unwrap();

        // Check the filed "use" request details and NeedsGrant wording.
        let err1 = agent.agent_may_use(&p_on).unwrap_err();
        let msg1 = match &err1 {
            Error::NeedsGrant(m) => m.clone(),
            other => panic!("expected NeedsGrant, got {other:?}"),
        };
        let reqs = store.requests().unwrap();
        assert_eq!(reqs.len(), 1);
        let req_id = reqs[0].id.clone();
        assert_eq!(reqs[0].kind, "use");
        assert_eq!(reqs[0].reason, "use your environment");
        assert!(msg1.contains(&p_on), "{msg1}");
        assert!(msg1.contains(&req_id), "{msg1}");
        assert!(msg1.contains("VMMate's menu bar"), "{msg1}");
        assert!(
            msg1.contains(&format!("vmmate share approve {req_id}")),
            "{msg1}"
        );
        assert!(msg1.contains("run_windows_program without env"), "{msg1}");
        assert!(!msg1.contains('\u{2014}'), "{msg1}");

        // Offline person env is gated the same way (online OR offline).
        let err_off = crate::mcp::dispatch(&agent, "stop", &json!({"env": p_off}))
            .err()
            .expect("offline person env must also require use grant");
        assert!(matches!(err_off, Error::NeedsGrant(_)), "{err_off}");

        // Non-allowlist tools naming env are all gated (default deny).
        for (tool, args) in [
            ("run", json!({"env": p_on, "exe": "C:\\a.exe"})),
            ("launch", json!({"env": p_on, "exe": "C:\\a.exe"})),
            (
                "install_dependency",
                json!({"env": p_on, "dependency": "vcredist-x64"}),
            ),
            (
                "run_windows_program",
                json!({"env": p_on, "path": "C:\\a.exe"}),
            ),
            ("stop", json!({"env": p_on})),
            ("env_reset", json!({"env": p_on})),
            ("env_destroy", json!({"env": p_on})),
            ("env_snapshot", json!({"env": p_on})),
            ("env_restore", json!({"env": p_on, "snapshot": "s1"})),
            ("app_rollback", json!({"env": p_on})),
            ("present", json!({"env": p_on})),
            ("base_snapshot", json!({"env": p_on, "name": "copy"})),
            (
                "profile_set",
                json!({"env": p_on, "exe": "a.exe", "overrides": null}),
            ),
            ("serial_attach", json!({"env": p_on, "device": "COM1"})),
            ("serial_detach", json!({"env": p_on, "device": "COM1"})),
            ("click", json!({"env": p_on, "hwnd": 1})),
            ("type", json!({"env": p_on, "hwnd": 1, "text": "x"})),
            ("key", json!({"env": p_on, "hwnd": 1, "key": "enter"})),
            ("set_text", json!({"env": p_on, "hwnd": 1, "text": "x"})),
            ("menu", json!({"env": p_on, "hwnd": 1, "id": 1})),
            ("close", json!({"env": p_on, "hwnd": 1})),
            ("end_session", json!({"env": p_on})),
            ("install", json!({"env": p_on, "path": "/tmp/x.exe"})),
            (
                "more_tools",
                json!({"tool": "env_destroy", "args": {"env": p_on}}),
            ),
        ] {
            let e = crate::mcp::dispatch(&agent, tool, &args)
                .err()
                .expect("refused");
            assert!(
                matches!(e, Error::NeedsGrant(_)),
                "{tool}: expected NeedsGrant, got {e:?}"
            );
        }
        // env_destroy did not doom or delete the person's environment.
        assert!(!agent.is_doomed(&p_on));
        assert!(agent.meta(&p_on).is_ok());

        // Allowlisted read-only tools work without a "use" grant, and runtime_cancel /
        // network_set return their own PolicyViolation.
        crate::mcp::dispatch(&agent, "status", &json!({"env": p_on})).unwrap();
        crate::mcp::dispatch(&agent, "env_snapshots", &json!({"env": p_on})).unwrap();
        crate::mcp::dispatch(&agent, "network_log", &json!({"env": p_on})).unwrap();
        // nothing ran there yet: the read is let through and finds no run
        let rl_err = crate::mcp::dispatch(&agent, "run_log", &json!({"env": p_on}))
            .err()
            .expect("no runs yet");
        assert!(matches!(rl_err, Error::NotFound(_)), "{rl_err}");
        let rc_err = crate::mcp::dispatch(
            &agent,
            "runtime_cancel",
            &json!({"env": p_on, "exe": "C:\\a.exe"}),
        )
        .err()
        .expect("runtime_cancel refuses person's env itself");
        assert!(matches!(rc_err, Error::PolicyViolation(_)), "{rc_err}");
        let ns_err = crate::mcp::dispatch(
            &agent,
            "network_set",
            &json!({"env": p_on, "internet": false}),
        )
        .err()
        .expect("network_set refuses person's env itself");
        assert!(matches!(ns_err, Error::PolicyViolation(_)), "{ns_err}");

        // Approving the "use" request lets the agent use the environment.
        store.approve(&req_id).unwrap();
        assert!(agent.agent_use_allowed(&p_on));
        agent.agent_may_use(&p_on).unwrap();
        crate::mcp::dispatch(&agent, "stop", &json!({"env": p_on})).unwrap();

        // Revoking the "use" grant leaves the person's own internet on and blocks agents again.
        let dev_id = store
            .devices()
            .unwrap()
            .into_iter()
            .find(|d| d.env == p_on && d.kind == "use")
            .unwrap()
            .id;
        store.revoke_any(&dev_id).unwrap();
        let pol: Policy =
            serde_json::from_slice(&std::fs::read(agent.egress_policy_path(&p_on)).unwrap())
                .unwrap();
        assert!(pol.internet, "person's own internet must stay on");
        assert!(!agent.agent_use_allowed(&p_on));
        assert!(matches!(
            agent.agent_may_use(&p_on),
            Err(Error::NeedsGrant(_))
        ));

        // Test setting allows using the person's environment without a grant.
        agent.set_agent_internet_test(true);
        assert!(agent.agent_use_allowed(&p_on));
        agent.agent_may_use(&p_on).unwrap();
        agent.set_agent_internet_test(false);

        // Remembered "use" denial returns the store's PolicyViolation unchanged.
        let req2 = store
            .requests()
            .unwrap()
            .into_iter()
            .find(|r| r.env.as_deref() == Some(&p_on) && r.kind == "use")
            .unwrap();
        store.deny(&req2.id).unwrap();
        match agent.agent_may_use(&p_on) {
            Err(Error::PolicyViolation(m)) => {
                assert!(
                    m.contains(&format!(
                        "the person said no to agents using environment {p_on}"
                    )),
                    "{m}"
                );
                assert!(
                    m.contains(&format!("vmmate share device add {p_on} use")),
                    "{m}"
                );
            }
            other => panic!("expected PolicyViolation, got {other:?}"),
        }

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_cannot_snapshot_or_refresh_default_windows_base() {
        let (root, _) = orphan_home("agent-dflt-base");
        let agent = open_fake(&root);
        agent.serve_agent();
        let id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();

        for name in [
            crate::setup::DEFAULT_WINDOWS_BASE.to_string(),
            crate::setup::DEFAULT_WINDOWS_BASE.to_ascii_uppercase(),
            format!("{}-vcrun", crate::setup::DEFAULT_WINDOWS_BASE),
            format!("{}-VCRUN", crate::setup::DEFAULT_WINDOWS_BASE),
            format!("{}-dotnet48", crate::setup::DEFAULT_WINDOWS_BASE),
            format!("{}-vcrun-dotnet48", crate::setup::DEFAULT_WINDOWS_BASE),
            "sample-settings-base".to_string(),
            "SAMPLE-SETTINGS-BASE".to_string(),
        ] {
            let err = agent.base_snapshot(&id, &name).unwrap_err();
            assert!(
                matches!(err, Error::PolicyViolation(ref m) if m == "that name is kept for VMMate's own default base"),
                "{name}: {err:?}"
            );
            let err_mcp =
                crate::mcp::dispatch(&agent, "base_snapshot", &json!({"env": id, "name": name}))
                    .err()
                    .expect("agent base_snapshot of default base refused");
            assert!(
                matches!(err_mcp, Error::PolicyViolation(_)),
                "{name}: {err_mcp:?}"
            );
            let err_ref = agent.base_refresh("b", &name, None).unwrap_err();
            assert!(
                matches!(err_ref, Error::PolicyViolation(ref m) if m == "that name is kept for VMMate's own default base"),
                "{name}: {err_ref:?}"
            );
        }

        // The person is still allowed to snapshot into DEFAULT_WINDOWS_BASE.
        drop(agent);
        let person = open_fake(&root);
        person
            .base_snapshot(&id, crate::setup::DEFAULT_WINDOWS_BASE)
            .unwrap();
        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn network_set_lock_prevents_agent_from_overwriting_persons_off() {
        let (root, _) = orphan_home("net-race-lock");
        let home = root.join("home");
        let agent = open_fake(&root);
        agent.serve_agent();
        let id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let store = crate::grants::Store::new(agent.home());
        store.add_device(&id, "internet", None, "cli").unwrap();
        agent.network_set(Some(&id), true, None).unwrap();

        // Hold the per-env network lock while an agent call tries to turn internet on, simulating
        // an agent call racing a person's turn-off: the agent must wait until the lock is freed,
        // re-read the record, see person_off, and refuse without overwriting the person's off.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let home_for_holder = home.clone();
        let id_for_holder = id.clone();
        let holder = std::thread::spawn(move || {
            with_env_net_lock(&home_for_holder, &id_for_holder, || {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                // Write the person's off + policy under the lock before releasing it.
                let p = home_for_holder
                    .join("envs")
                    .join(format!("{id_for_holder}.json"));
                let mut m: EnvMeta = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                m.net.internet_off = true;
                m.net.person_off = true;
                write_durable(&p, &serde_json::to_vec_pretty(&m).unwrap())?;
                crate::grants::Store::new(&home_for_holder)
                    .remove_device(&id_for_holder, "internet")?;
                write_policy_from_meta(&home_for_holder, &m)?;
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        let root_for_agent = root.clone();
        let id_for_agent = id.clone();
        let waiter = std::thread::spawn(move || {
            let a = open_fake(&root_for_agent);
            a.serve_agent();
            a.network_set(Some(&id_for_agent), true, None)
        });
        std::thread::sleep(Duration::from_millis(50));
        release_tx.send(()).unwrap();
        holder.join().unwrap();

        let agent_res = waiter.join().unwrap();
        assert!(
            matches!(agent_res, Err(Error::PolicyViolation(_))),
            "expected PolicyViolation after re-reading person_off, got {agent_res:?}"
        );
        let final_meta = agent.meta(&id).unwrap();
        assert!(final_meta.net.person_off);
        assert!(final_meta.net.internet_off);
        let final_pol: Policy =
            serde_json::from_slice(&std::fs::read(agent.egress_policy_path(&id)).unwrap()).unwrap();
        assert!(!final_pol.internet);

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_reset_and_restore_keep_grant_on_same_env_only() {
        let (root, _) = orphan_home("agent-inet-life");
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        let v1 = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let e1 = v1["env"].as_str().unwrap().to_string();
        store.add_device(&e1, "internet", None, "cli").unwrap();
        agent.network_set(Some(&e1), true, None).unwrap();
        assert!(agent.net_policy(&agent.meta(&e1).unwrap()).internet);

        // env_snapshot + env_restore keep the grant for e1.
        let snap = agent.env_snapshot(&e1, "before").unwrap();
        let snap_id = snap["snapshot"]["id"].as_str().unwrap().to_string();
        agent.env_restore(&e1, &snap_id).unwrap();
        assert!(store.has_device(&e1, "internet"));
        assert!(agent.net_policy(&agent.meta(&e1).unwrap()).internet);

        // env_reset keeps the grant for e1.
        agent.env_reset(&e1).unwrap();
        assert!(store.has_device(&e1, "internet"));
        assert!(agent.net_policy(&agent.meta(&e1).unwrap()).internet);

        // base_snapshot does not carry e1's grant to a new environment forked from that base.
        agent.base_snapshot(&e1, "snapbase").unwrap();
        let v2 = agent
            .env_create_with(
                "snapbase",
                Some("wine"),
                Some("internet"),
                GuardAsk::default(),
            )
            .unwrap();
        let e2 = v2["env"].as_str().unwrap().to_string();
        assert_ne!(e1, e2);
        assert!(store.has_device(&e1, "internet"));
        assert!(!store.has_device(&e2, "internet"));
        assert_eq!(agent.meta(&e2).unwrap().egress, None);
        assert_eq!(v2["internet"]["state"], "waiting_for_person");

        // env_destroy clears e1's grant.
        agent.env_destroy(&e1).unwrap();
        assert!(!store.has_device(&e1, "internet"));

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_serve_env_destroy_arrival_does_not_doom_persons_env() {
        let (root, _) = orphan_home("mcp-arrival-use");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();

        // Both direct env_destroy and more_tools-wrapped env_destroy arriving on mcp::serve must
        // refuse with needs_grant and never doom or delete the person's environment.
        let reqs = format!(
            "{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "env_destroy", "arguments": {"env": p_id}},
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "more_tools",
                    "arguments": {"tool": "env_destroy", "args": {"env": p_id}},
                },
            }),
        );
        let mut out = Vec::new();
        crate::mcp::serve(&agent, std::io::Cursor::new(reqs.as_bytes()), &mut out).unwrap();

        assert!(!agent.is_doomed(&p_id), "arrival hook must not doom env");
        assert!(agent.meta(&p_id).is_ok(), "person env record must stay");
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for reply in &lines {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert_eq!(
                reply["result"]["structuredContent"]["error"]["kind"], "needs_grant",
                "{reply}"
            );
        }

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn share_request_internet_for_persons_env_is_refused() {
        let (root, _) = orphan_home("agent-inet-mcp");
        let person = open_fake(&root);
        let pv_off = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let p_off = pv_off["env"].as_str().unwrap().to_string();
        let pv_on = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap();
        let p_on = pv_on["env"].as_str().unwrap().to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let av = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap();
        let a_id = av["env"].as_str().unwrap().to_string();

        // Both a person's offline and online environments are refused for kind "internet"
        // (agents use kind "use" for a person's environment).
        for p_env in [&p_off, &p_on] {
            let err = crate::mcp::dispatch(
                &agent,
                "share_request",
                &json!({"kind": "internet", "env": p_env, "reason": "need internet"}),
            )
            .err()
            .expect("the person's environment is refused for kind internet");
            assert!(
                matches!(&err, Error::PolicyViolation(m) if m.contains("is the person's") && m.contains("use")),
                "{p_env}: {err:?}"
            );
        }

        let ok = crate::mcp::dispatch(
            &agent,
            "share_request",
            &json!({"kind": "internet", "env": a_id, "reason": "need internet"}),
        )
        .unwrap()
        .json;
        assert_eq!(ok["kind"], "internet");
        assert_eq!(ok["state"], "pending");

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_look_never_starts() {
        let (root, _) = orphan_home("review2-look");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let p_dir = person.meta(&p_id).unwrap().dir;
        // Remove the initial egress dir written by env_create so we prove look tools never
        // recreate policy.json or start a broker.
        let _ = std::fs::remove_dir_all(person.egress_dir(&p_id));
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let store = crate::grants::Store::new(agent.home());

        let look_calls = |env: &str| {
            vec![
                ("windows", json!({"env": env})),
                ("wait_window", json!({"env": env, "title": "Main"})),
                ("controls", json!({"env": env, "hwnd": 1})),
                ("find", json!({"env": env, "hwnd": 1, "label": "OK"})),
                ("menus", json!({"env": env, "hwnd": 1})),
                ("get_text", json!({"env": env, "hwnd": 1})),
                ("read_text", json!({"env": env, "hwnd": 1})),
                ("screenshot", json!({"env": env})),
                ("screenshot", json!({"env": env, "hwnd": 1})),
            ]
        };

        // Agent without a yes on the person's stopped, online environment.
        for (tool, args) in look_calls(&p_id) {
            let err = crate::mcp::dispatch(&agent, tool, &args)
                .err()
                .unwrap_or_else(|| panic!("{tool} must refuse stopped person env"));
            assert_eq!(err.kind(), "not_running", "{tool}: {err:?}");
            assert!(
                err.to_string().contains("run_windows_program"),
                "{tool}: {err}"
            );
        }
        assert!(
            store.requests().unwrap().is_empty(),
            "no use request filed by look tools"
        );
        assert_eq!(
            crate::egress::broker_state(&agent.egress_dir(&p_id)),
            crate::egress::BrokerState::Never
        );
        assert!(!agent.egress_policy_path(&p_id).exists());
        assert!(!crate::env::prefix_is_running(&p_dir));
        assert!(
            !crate::env::wine_server_dir(&p_dir)
                .unwrap()
                .join("socket")
                .exists()
        );
        assert!(lk(&agent.helper_procs).idle.is_empty());
        // A helper that reads a running environment joins its broker and never starts one.
        let spec = ProfileSpec {
            engine_root: root.join("engine"),
            env_root: p_dir.clone(),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        };
        let joined = agent
            .with_egress(
                ConfinedSpawner::new(&spec).unwrap(),
                &p_dir,
                NetStart::JoinOnly,
            )
            .unwrap();
        assert!(
            !joined
                .child_env(&[])
                .iter()
                .any(|(k, _)| k == crate::egress::ENV)
        );
        assert!(!agent.egress_policy_path(&p_id).exists());

        // Host-only window list stays allowed on a stopped environment.
        let host_only = crate::mcp::dispatch(
            &agent,
            "windows",
            &json!({"env": p_id, "guest": false, "host": true}),
        )
        .unwrap()
        .json;
        assert!(host_only.get("host_windows").is_some(), "{host_only}");
        assert!(host_only.get("windows").is_none(), "{host_only}");

        // wait_window with gone:true treats a stopped environment as gone.
        let gone = crate::mcp::dispatch(
            &agent,
            "wait_window",
            &json!({"env": p_id, "title": "Main", "gone": true}),
        )
        .unwrap()
        .json;
        assert_eq!(gone["gone"], true, "{gone}");

        // Same calls in an agent-made stopped environment.
        for (tool, args) in look_calls(&a_id) {
            let err = crate::mcp::dispatch(&agent, tool, &args)
                .err()
                .unwrap_or_else(|| panic!("{tool} must refuse stopped agent env"));
            assert_eq!(err.kind(), "not_running", "{tool}: {err:?}");
            assert!(
                err.to_string().contains("run_windows_program"),
                "{tool}: {err}"
            );
        }
        drop(agent);

        // Same calls as the person.
        let person = open_fake(&root);
        for (tool, args) in look_calls(&p_id) {
            let err = crate::mcp::dispatch(&person, tool, &args)
                .err()
                .unwrap_or_else(|| panic!("{tool} must refuse stopped env for person"));
            assert_eq!(err.kind(), "not_running", "{tool}: {err:?}");
            assert!(
                err.to_string().contains("run_windows_program"),
                "{tool}: {err}"
            );
        }
        let gone_person = crate::mcp::dispatch(
            &person,
            "wait_window",
            &json!({"env": p_id, "title": "Main", "gone": true}),
        )
        .unwrap()
        .json;
        assert_eq!(gone_person["gone"], true, "{gone_person}");

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_look_at_a_guarded_steam_environment_never_starts() {
        let (root, _) = orphan_home("review2-look-guard");
        let person = open_fake(&root);
        let id = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let mut meta = person.meta(&id).unwrap();
        meta.egress = Some("steam".into());
        meta.steam_appid = Some("440".into());
        meta.input_only = Some(vec![
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Team Fortress 2\\tf_win64.exe"
                .into(),
        ]);
        write_durable(&person.meta_path(&id), &serde_json::to_vec(&meta).unwrap()).unwrap();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        assert!(agent.steam_guard_of(&id).is_some());
        for (tool, args) in [
            ("screenshot", json!({"env": id, "hwnd": 1})),
            ("controls", json!({"env": id, "hwnd": 1})),
            ("menus", json!({"env": id, "hwnd": 1})),
            ("find", json!({"env": id, "hwnd": 1, "label": "OK"})),
            ("get_text", json!({"env": id, "hwnd": 1})),
            ("read_text", json!({"env": id, "hwnd": 1})),
            ("windows", json!({"env": id})),
            ("wait_window", json!({"env": id, "title": "x"})),
        ] {
            let err = crate::mcp::dispatch(&agent, tool, &args)
                .err()
                .unwrap_or_else(|| panic!("{tool} must refuse a stopped guarded environment"));
            assert_eq!(err.kind(), "not_running", "{tool}: {err:?}");
        }
        assert!(lk(&agent.helper_procs).idle.is_empty());
        assert!(!lk(&agent.env_locks).contains_key(&id));
        assert_eq!(
            crate::egress::broker_state(&agent.egress_dir(&id)),
            crate::egress::BrokerState::Never
        );
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(helper_reads(&input_only::wrap(
            &["a.exe".into()],
            os(&[input_only::CHECK, "1"])
        )));
        assert!(!helper_reads(&input_only::wrap(
            &["a.exe".into()],
            os(&["click", "1", "center", "center", "left"])
        )));
        assert!(!helper_reads(&input_only::wrap(
            &["a.exe".into()],
            os(&["close", "1"])
        )));

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_licence_press_reads_nothing_in_an_unguarded_steam_environment() {
        let (root, _) = orphan_home("licence-steam");
        let person = open_fake(&root);
        let id = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let mut meta = person.meta(&id).unwrap();
        meta.egress = Some("steam".into());
        meta.steam_appid = Some("440".into());
        meta.input_only = None;
        meta.agent_created = true;
        write_durable(&person.meta_path(&id), &serde_json::to_vec(&meta).unwrap()).unwrap();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        for (tool, args) in [
            (
                "click",
                json!({"env": id, "hwnd": 1, "accepts_licence": true}),
            ),
            (
                "key",
                json!({"env": id, "hwnd": 1, "key": "enter", "accepts_licence": true}),
            ),
            ("type", json!({"env": id, "hwnd": 1, "text": "a\n"})),
        ] {
            let err = crate::mcp::dispatch(&agent, tool, &args)
                .err()
                .unwrap_or_else(|| panic!("{tool} must be refused"));
            assert_eq!(err.kind(), "policy_violation", "{tool}: {err:?}");
        }
        assert!(lk(&agent.helper_procs).idle.is_empty());
        assert!(!lk(&agent.env_locks).contains_key(&id));

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_look_never_keeps_the_person_out() {
        let (root, _) = orphan_home("review2-look-lock");
        let person = open_fake(&root);
        let id = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        for (tool, args) in [
            ("windows", json!({"env": id})),
            ("screenshot", json!({"env": id, "hwnd": 1})),
        ] {
            let e = crate::mcp::dispatch(&agent, tool, &args).err().unwrap();
            assert_eq!(e.kind(), "not_running", "{tool}: {e:?}");
            assert!(!lk(&agent.env_locks).contains_key(&id), "{tool}");
        }
        // `installed_programs` reads a stopped environment, so it takes the lock; the server lets
        // go of it after the call, while the agent's session goes on.
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "installed_programs", "arguments": {"env": id}}});
        crate::mcp::dispatch(&agent, "installed_programs", &json!({"env": id})).unwrap();
        assert!(lk(&agent.env_read_locks).contains(&id));
        let mut out = Vec::new();
        crate::mcp::serve(&agent, format!("{line}\n").as_bytes(), &mut out).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("\"error\""));
        assert!(lk(&agent.env_read_locks).is_empty());

        let person = open_fake(&root);
        let t = Instant::now();
        person.lock_env(&id).unwrap();
        assert!(t.elapsed() < Duration::from_secs(3));

        drop(person);
        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_every_tool_is_classified() {
        use std::collections::{BTreeMap, BTreeSet};

        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum Class {
            Looks,
            Reads,
            Refuses(&'static str),
            Acts,
            NoEnv,
        }

        let mut table: Vec<(&str, Class)> = vec![
            ("run_windows_program", Class::Acts),
            ("selftest", Class::NoEnv),
            ("engine_warm", Class::NoEnv),
            ("base_create", Class::NoEnv),
            ("base_refresh", Class::NoEnv),
            ("base_snapshot", Class::Acts),
            ("base_guard", Class::NoEnv),
            ("env_create", Class::NoEnv),
            (
                "network_set",
                Class::Refuses("runtime_net.rs:network_set refuses agent on person env"),
            ),
            ("network_log", Class::Reads),
            ("nvidia_set", Class::NoEnv),
            ("env_reset", Class::Acts),
            ("env_destroy", Class::Acts),
            ("env_snapshot", Class::Acts),
            ("env_snapshots", Class::Reads),
            ("env_restore", Class::Acts),
            ("app_rollback", Class::Acts),
            ("env_list", Class::NoEnv),
            ("install", Class::Acts),
            ("installed_programs", Class::Reads),
            ("fetch_installer", Class::Acts),
            ("install_dependency", Class::Acts),
            ("launch", Class::Acts),
            ("check_imports", Class::Reads),
            ("profile_explain", Class::Reads),
            (
                "runtime_cancel",
                Class::Refuses("runtime.rs:runtime_cancel refuses agent on person env"),
            ),
            ("profile_set", Class::Acts),
            ("compat_verdict", Class::NoEnv),
            ("run", Class::Acts),
            ("stop", Class::Acts),
            ("present", Class::Acts),
            ("status", Class::Reads),
            ("windows", Class::Looks),
            ("frame_stats", Class::Reads),
            ("wait_window", Class::Looks),
            ("controls", Class::Looks),
            ("find", Class::Looks),
            ("menus", Class::Looks),
            ("menu", Class::Acts),
            ("screenshot", Class::Looks),
            ("click", Class::Acts),
            ("type", Class::Acts),
            ("key", Class::Acts),
            ("end_session", Class::Acts),
            ("close", Class::Acts),
            ("set_text", Class::Acts),
            ("get_text", Class::Looks),
            ("read_text", Class::Looks),
            ("collect_artifacts", Class::Acts),
            ("run_log", Class::Reads),
            ("recipe_run", Class::NoEnv),
            ("app_setup", Class::NoEnv),
            ("serial_list", Class::Reads),
            ("serial_attach", Class::Acts),
            ("serial_detach", Class::Acts),
            (
                "share_request",
                Class::Refuses(
                    "grants.rs:check_internet_grant_env refuses internet on person env; other kinds only file a pending request",
                ),
            ),
            ("share_list", Class::NoEnv),
            ("share_revoke", Class::NoEnv),
            ("more_tools", Class::NoEnv),
        ];
        if crate::runtime::store_guard_on() {
            table.push(("store_guard", Class::Acts));
        }
        if vmmate_compatdb::intel::enabled() {
            table.push(("install_silent", Class::Acts));
        }
        #[cfg(feature = "steam-login")]
        table.push(("steam_login", Class::Acts));

        let listed = crate::mcp::tools();
        let schemas: BTreeMap<&str, &Value> = listed
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t))
            .collect();
        let mut classified: BTreeMap<&str, Class> = BTreeMap::new();
        for (name, class) in &table {
            assert!(
                classified.insert(*name, *class).is_none(),
                "duplicate tool in classification table: {name}"
            );
            assert!(
                schemas.contains_key(*name),
                "classification table names tool {name:?} that does not exist in mcp::tools()"
            );
        }
        for name in schemas.keys() {
            assert!(
                classified.contains_key(*name),
                "tool {name:?} in mcp::tools() is missing from classification table"
            );
        }

        let takes_env = |name: &str| {
            schemas[name]["inputSchema"]["properties"]
                .as_object()
                .is_some_and(|p| p.contains_key("env"))
        };
        for (&name, &class) in &classified {
            match class {
                Class::NoEnv => assert!(!takes_env(name), "{name} takes env, cannot be NoEnv"),
                Class::Refuses(where_refused) => {
                    assert!(!where_refused.is_empty(), "{name} needs refusal location");
                    assert!(takes_env(name), "{name} takes no env, should be NoEnv");
                }
                _ => assert!(takes_env(name), "{name} takes no env, should be NoEnv"),
            }
        }

        let grant_discovery: BTreeSet<&str> =
            ["share_request", "share_list", "share_revoke", "more_tools"]
                .into_iter()
                .collect();
        let expected_allow: BTreeSet<&str> = classified
            .iter()
            .filter_map(|(&name, &class)| {
                let allowed = match class {
                    Class::Looks | Class::Reads | Class::Refuses(_) => takes_env(name),
                    Class::Acts | Class::NoEnv => false,
                } || grant_discovery.contains(name);
                allowed.then_some(name)
            })
            .collect();
        let actual_allow: BTreeSet<&str> = crate::mcp::AGENT_PERSON_ENV_ALLOWLIST
            .iter()
            .copied()
            .collect();
        assert_eq!(
            actual_allow, expected_allow,
            "AGENT_PERSON_ENV_ALLOWLIST drifted from tool classification"
        );
        for (&name, &class) in &classified {
            if class == Class::Acts {
                assert!(
                    !actual_allow.contains(name),
                    "Acts tool {name} must not be on AGENT_PERSON_ENV_ALLOWLIST"
                );
            }
        }

        // Every Acts tool that takes env gives NeedsGrant on a person's env through
        // check_person_env_gate, and PolicyViolation after a no.
        let (root, _) = orphan_home("review2-classify");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let acts_with_env: Vec<&str> = classified
            .iter()
            .filter_map(|(&n, &c)| (c == Class::Acts && takes_env(n)).then_some(n))
            .collect();
        assert!(!acts_with_env.is_empty());
        for &name in &acts_with_env {
            let err =
                crate::mcp::check_person_env_gate(&agent, name, &json!({"env": p_id})).unwrap_err();
            assert!(
                matches!(err, Error::NeedsGrant(_)),
                "{name}: expected NeedsGrant, got {err:?}"
            );
        }
        let store = crate::grants::Store::new(agent.home());
        let req_id = store.requests().unwrap()[0].id.clone();
        store.deny(&req_id).unwrap();
        for &name in &acts_with_env {
            let err =
                crate::mcp::check_person_env_gate(&agent, name, &json!({"env": p_id})).unwrap_err();
            assert!(
                matches!(err, Error::PolicyViolation(_)),
                "{name}: expected PolicyViolation after no, got {err:?}"
            );
        }

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_collect_needs_yes() {
        let (root, _) = orphan_home("review2-collect");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let p_dir = person.meta(&p_id).unwrap().dir;
        std::fs::write(p_dir.join("drive_c/secret.txt"), b"person-data").unwrap();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let a_dir = agent.meta(&a_id).unwrap().dir;
        std::fs::write(a_dir.join("drive_c/own.txt"), b"agent-data").unwrap();
        let store = crate::grants::Store::new(agent.home());

        // Refused without a yes on the person's env.
        let err = crate::mcp::dispatch(
            &agent,
            "collect_artifacts",
            &json!({"env": p_id, "paths": ["C:\\secret.txt"]}),
        )
        .err()
        .expect("collect_artifacts on person's env needs yes");
        assert!(matches!(err, Error::NeedsGrant(_)), "{err:?}");
        let req_id = store.requests().unwrap()[0].id.clone();

        // Copied after a yes.
        let approved = store.approve(&req_id).unwrap();
        let use_id = approved["id"].as_str().unwrap().to_string();
        let ok = crate::mcp::dispatch(
            &agent,
            "collect_artifacts",
            &json!({"env": p_id, "paths": ["C:\\secret.txt"]}),
        )
        .unwrap()
        .json;
        assert_eq!(ok["artifacts"][0]["text"], "person-data", "{ok}");

        // Refused with PolicyViolation after revoking and denying.
        store.revoke_any(&use_id).unwrap();
        let err2 = crate::mcp::dispatch(
            &agent,
            "collect_artifacts",
            &json!({"env": p_id, "paths": ["C:\\secret.txt"]}),
        )
        .err()
        .unwrap();
        assert!(matches!(err2, Error::NeedsGrant(_)), "{err2:?}");
        let req2 = store.requests().unwrap()[0].id.clone();
        store.deny(&req2).unwrap();
        let denied = crate::mcp::dispatch(
            &agent,
            "collect_artifacts",
            &json!({"env": p_id, "paths": ["C:\\secret.txt"]}),
        )
        .err()
        .unwrap();
        assert!(matches!(denied, Error::PolicyViolation(_)), "{denied:?}");

        // Unasked in the agent's own environment.
        let own = crate::mcp::dispatch(
            &agent,
            "collect_artifacts",
            &json!({"env": a_id, "paths": ["C:\\own.txt"]}),
        )
        .unwrap()
        .json;
        assert_eq!(own["artifacts"][0]["text"], "agent-data", "{own}");
        assert!(store.requests().unwrap().is_empty());

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_off_wins_over_start() {
        let (root, _) = orphan_home("review2-off-wins");
        let make_spec = |dir: &Path| ProfileSpec {
            engine_root: root.join("engine"),
            env_root: dir.to_path_buf(),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        };

        // 1. with_egress on an internet env: person turns it off right before the lock is taken;
        //    with_egress re-reads under the lock and writes policy.json with internet: false.
        let person = open_fake(&root);
        let id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let dir = person.meta(&id).unwrap().dir;
        let root_hook = root.clone();
        set_before_egress_lock(move |env_id| {
            let p = open_fake(&root_hook);
            p.network_set(Some(env_id), false, None).unwrap();
        });
        // ensure_proxy fails in unit tests (no controller binary), after write_net_policy ran
        // under with_env_net_lock from the fresh record.
        let _ = person.with_egress(
            ConfinedSpawner::new(&make_spec(&dir)).unwrap(),
            &dir,
            NetStart::Start,
        );
        let pol: Policy =
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&id)).unwrap())
                .unwrap();
        assert!(!pol.internet, "off must win over with_egress policy write");

        // 2. with_egress on an agent vendor env: revoking the vendor grant while another thread
        //    holds the lock makes with_egress re-read None and return an offline spawner.
        drop(person);
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());
        let v_id = agent
            .env_create_with("b", Some("wine"), Some("gog"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let v_req = store.requests().unwrap()[0].id.clone();
        let v_grant = store.approve(&v_req).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        agent.network_set(Some(&v_id), true, None).unwrap();
        let v_dir = agent.meta(&v_id).unwrap().dir;
        let home_hook = agent.home().to_path_buf();
        let grant_hook = v_grant.clone();
        set_before_egress_lock(move |_| {
            crate::grants::Store::new(&home_hook)
                .revoke_any(&grant_hook)
                .unwrap();
        });
        let spawner = agent
            .with_egress(
                ConfinedSpawner::new(&make_spec(&v_dir)).unwrap(),
                &v_dir,
                NetStart::Start,
            )
            .unwrap();
        let envs = spawner.child_env(&[]);
        assert!(
            !envs.iter().any(|(k, _)| k == crate::egress::ENV),
            "revoked vendor env must start offline: {envs:?}"
        );
        drop(agent);

        // 3. env_restore: person turns the env off after restore read the initial meta and before
        //    the restore policy write; policy.json stays off.
        let person = open_fake(&root);
        let r_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let snap = person.env_snapshot(&r_id, "before").unwrap()["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let root_hook2 = root.clone();
        set_before_restore_policy(move |env_id| {
            let p = open_fake(&root_hook2);
            p.network_set(Some(env_id), false, None).unwrap();
        });
        person.env_restore(&r_id, &snap).unwrap();
        let r_meta = person.meta(&r_id).unwrap();
        assert!(r_meta.net.internet_off && r_meta.net.person_off);
        let r_pol: Policy =
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&r_id)).unwrap())
                .unwrap();
        assert!(
            !r_pol.internet,
            "off must win over env_restore policy write"
        );

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_broker_ends_before_offline_start() {
        use crate::egress::{
            BrokerState, broker_started, broker_state, stop_requested, take_broker_lock,
            write_broker_state,
        };
        use std::os::unix::fs::PermissionsExt;

        let (root, _) = orphan_home("review2-broker-end");
        let make_spec = |dir: &Path| ProfileSpec {
            engine_root: root.join("engine"),
            env_root: dir.to_path_buf(),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        };

        let spawn_fake_broker = |egress_dir: &Path| {
            std::fs::create_dir_all(egress_dir).unwrap();
            let lock = take_broker_lock(egress_dir).unwrap().unwrap();
            write_broker_state(egress_dir, "running");
            let nonce = broker_started(egress_dir, Path::new("/tmp/fake/egress.sock")).unwrap();
            let d = egress_dir.to_path_buf();
            // Bounded, so a broker nobody asks to stop fails the test instead of hanging it: the
            // thread returns whether it was asked.
            std::thread::spawn(move || {
                let t = Instant::now();
                while !stop_requested(&d, &nonce) {
                    if t.elapsed() > Duration::from_secs(20) {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                write_broker_state(&d, "stopped");
                drop(lock);
                true
            })
        };

        // 1. Agent vendor env: revoke_any stops its broker and reports network_ended: true, then
        //    with_egress on a running broker for that revoked vendor env stops it (Start & JoinOnly)
        //    and returns Busy if a broker refuses to stop.
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());
        let gog_id = agent
            .env_create_with("b", Some("wine"), Some("gog"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let gog_req = store.requests().unwrap()[0].id.clone();
        let gog_grant = store.approve(&gog_req).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        agent.network_set(Some(&gog_id), true, None).unwrap();
        let gog_dir = agent.meta(&gog_id).unwrap().dir;
        let gog_egress = agent.egress_dir(&gog_id);

        let broker = spawn_fake_broker(&gog_egress);
        let (rev_val, _) = store.revoke_any(&gog_grant).unwrap();
        assert!(broker.join().unwrap(), "the broker was never asked to stop");
        assert_eq!(rev_val["network_ended"], true, "{rev_val}");
        assert_eq!(broker_state(&gog_egress), BrokerState::Stopped);

        // Revoked vendor env with a live broker: a join leaves it alone and names none (a look
        // changes nothing), a start stops it before starting offline.
        let broker = spawn_fake_broker(&gog_egress);
        for (net, after) in [
            (NetStart::JoinOnly, BrokerState::Running),
            (NetStart::Start, BrokerState::Stopped),
        ] {
            let sp = agent
                .with_egress(
                    ConfinedSpawner::new(&make_spec(&gog_dir)).unwrap(),
                    &gog_dir,
                    net,
                )
                .unwrap();
            assert_eq!(broker_state(&gog_egress), after, "{net:?}");
            assert!(
                !sp.child_env(&[])
                    .iter()
                    .any(|(k, _)| k == crate::egress::ENV)
            );
        }
        assert!(broker.join().unwrap(), "the broker was never asked to stop");

        // Stuck broker (never releases lock): with_egress returns Busy and starts nothing.
        let stuck_lock = take_broker_lock(&gog_egress).unwrap().unwrap();
        write_broker_state(&gog_egress, "running");
        let _ = broker_started(&gog_egress, Path::new("/tmp/fake/egress.sock")).unwrap();
        let busy = with_broker_stop_wait(Duration::from_millis(120), || {
            agent.with_egress(
                ConfinedSpawner::new(&make_spec(&gog_dir)).unwrap(),
                &gog_dir,
                NetStart::Start,
            )
        })
        .err()
        .expect("stuck broker must return Busy");
        assert!(
            matches!(&busy, Error::Busy(m) if m.contains("earlier network connection has not ended yet")),
            "{busy:?}"
        );
        // Also verify revoke_any reports network_ended: false when a vendor broker does not end.
        let gog_grant2 = store
            .add_device_narrowing_vendor(&gog_id, "internet", None, Some("gog"), "cli")
            .unwrap()
            .0
            .id;
        let (rev_stuck, _) =
            with_broker_stop_wait(Duration::from_millis(120), || store.revoke_any(&gog_grant2))
                .unwrap();
        assert_eq!(rev_stuck["network_ended"], false, "{rev_stuck}");
        write_broker_state(&gog_egress, "stopped");
        drop(stuck_lock);
        drop(agent);

        // 2. Newly listed always-offline internet env with a running broker: with_egress rewrites
        //    policy.json to off and stops the broker before starting offline.
        let person = open_fake(&root);
        let listed_base = "newly-offline-base";
        let bd = root.join("engine/bases").join(listed_base);
        std::fs::create_dir_all(bd.join("drive_c/windows")).unwrap();
        std::fs::copy(
            root.join("engine/bases/b/system.reg"),
            bd.join("system.reg"),
        )
        .unwrap();
        let p_id = person
            .env_create_with(
                listed_base,
                Some("wine"),
                Some("internet"),
                GuardAsk::default(),
            )
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let p_dir = person.meta(&p_id).unwrap().dir;
        let p_egress = person.egress_dir(&p_id);

        let list_path = person.home().join(crate::alwaysoffline::FILE);
        std::fs::write(&list_path, br#"{"words":["newly-offline"]}"#).unwrap();
        std::fs::set_permissions(&list_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let broker = spawn_fake_broker(&p_egress);
        let sp = person
            .with_egress(
                ConfinedSpawner::new(&make_spec(&p_dir)).unwrap(),
                &p_dir,
                NetStart::Start,
            )
            .unwrap();
        assert!(broker.join().unwrap(), "the broker was never asked to stop");
        assert_eq!(broker_state(&p_egress), BrokerState::Stopped);
        let pol: Policy =
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&p_id)).unwrap())
                .unwrap();
        assert!(!pol.internet, "policy.json must be rewritten to off");
        assert!(
            !sp.child_env(&[])
                .iter()
                .any(|(k, _)| k == crate::egress::ENV)
        );

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review2_env_ids_lower_case_only() {
        let (root, _) = orphan_home("review2-lower-id");
        let person = open_fake(&root);
        // Ensure the created id contains at least one hex letter a-f.
        let id = loop {
            let candidate = person
                .env_create_with("b", Some("wine"), None, GuardAsk::default())
                .unwrap()["env"]
                .as_str()
                .unwrap()
                .to_string();
            if candidate.bytes().any(|b| matches!(b, b'a'..=b'f')) {
                break candidate;
            }
        };
        let upper = id.to_ascii_uppercase();
        assert_ne!(id, upper);
        let mixed: String = id
            .chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        let meta_err = agent.meta(&upper).unwrap_err();
        assert!(
            matches!(&meta_err, Error::InvalidArgument(m) if m.contains("bad environment id") && m.contains("16 characters, 0-9 and a-f")),
            "{meta_err:?}"
        );
        assert!(store.request_device(&upper, "use", None, "why").is_err());
        assert!(
            crate::mcp::dispatch(
                &agent,
                "share_request",
                &json!({"kind": "use", "env": upper, "reason": "why"}),
            )
            .is_err()
        );
        assert!(matches!(
            agent.network_set(Some(&upper), true, None),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            agent.base_snapshot(&upper, "snap"),
            Err(Error::InvalidArgument(_))
        ));
        assert!(store.requests().unwrap().is_empty());

        // After a no on the lower-case id, no spelling can file a new request.
        let req = store.request_device(&id, "use", None, "use it").unwrap();
        store.deny(&req.id).unwrap();
        for spelling in [&id, &upper, &mixed] {
            assert!(
                store
                    .request_device(spelling, "use", None, "again")
                    .is_err(),
                "spelling {spelling} must be refused"
            );
            assert!(
                crate::mcp::dispatch(
                    &agent,
                    "share_request",
                    &json!({"kind": "use", "env": spelling, "reason": "again"}),
                )
                .is_err(),
                "share_request for {spelling} must be refused"
            );
        }
        assert!(
            store.requests().unwrap().is_empty(),
            "no spelling may file a new request after denial"
        );

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review_high1_install_into_persons_env() {
        let (root, _) = orphan_home("review-high1");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let p_dir = person.meta(&p_id).unwrap().dir;
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        // Put the file inside hand-in so the file source check passes; only the person-env "use"
        // gate stops `install` from copying into the person's environment.
        let handin = crate::agent::ensure_handin(agent.home()).unwrap();
        let payload = handin.join("tool.exe");
        std::fs::write(&payload, b"MZ-high1").unwrap();
        let installed = p_dir.join("drive_c/vmmate/install/tool.exe");

        let err = crate::mcp::dispatch(
            &agent,
            "install",
            &json!({"env": p_id, "path": payload.to_string_lossy()}),
        )
        .err()
        .expect("agent install into person's env must be refused");
        assert!(
            matches!(err, Error::NeedsGrant(_)),
            "expected NeedsGrant, got {err:?}"
        );
        assert!(
            !installed.exists(),
            "payload must not be copied into person's env"
        );

        // Wrapped in more_tools is gated identically.
        let err_wrapped = crate::mcp::dispatch(
            &agent,
            "more_tools",
            &json!({"tool": "install", "args": {"env": p_id, "path": payload.to_string_lossy()}}),
        )
        .err()
        .expect("more_tools install into person's env must be refused");
        assert!(
            matches!(err_wrapped, Error::NeedsGrant(_)),
            "expected NeedsGrant via more_tools, got {err_wrapped:?}"
        );
        assert!(!installed.exists());

        // Once the person approves "use" for that environment, the same install call succeeds.
        crate::grants::Store::new(agent.home())
            .add_device(&p_id, "use", None, "cli")
            .unwrap();
        crate::mcp::dispatch(
            &agent,
            "install",
            &json!({"env": p_id, "path": payload.to_string_lossy()}),
        )
        .unwrap();
        assert!(installed.is_file());

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review_high2_setting_is_not_for_persons_envs() {
        let (root, _) = orphan_home("review-high2");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        drop(person);

        // Turn on the global "all agent environments" internet setting.
        crate::grants::set_agent_internet_setting(&root.join("home"), true).unwrap();

        let agent = open_fake(&root);
        agent.serve_agent();
        assert!(
            !agent.agent_use_allowed(&p_id),
            "all-agent-environments setting must never grant use of a person's env"
        );
        let err = crate::mcp::dispatch(&agent, "env_reset", &json!({"env": p_id}))
            .err()
            .expect("agent env_reset on person's env must be refused despite setting");
        assert!(
            matches!(err, Error::NeedsGrant(_)),
            "expected NeedsGrant, got {err:?}"
        );

        // The setting still applies to an environment the agent created itself.
        let av = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": "b", "services": "wine", "network": "internet"}),
        )
        .unwrap()
        .json;
        let a_id = av["env"].as_str().unwrap().to_string();
        assert_eq!(
            agent.meta(&a_id).unwrap().egress.as_deref(),
            Some("internet")
        );
        assert!(agent.net_policy(&agent.meta(&a_id).unwrap()).internet);

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review_high3_vendor_network_needs_a_yes() {
        let (root, _) = orphan_home("review-high3");
        let agent = open_fake(&root);
        agent.serve_agent();
        let store = crate::grants::Store::new(agent.home());

        // Agent env_create with vendor egress "gog": created offline with wanted_egress kept,
        // one internet request naming vendor "gog" filed.
        let v = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": "b", "services": "wine", "egress": "gog"}),
        )
        .unwrap()
        .json;
        let id = v["env"].as_str().unwrap().to_string();
        let meta = agent.meta(&id).unwrap();
        assert_eq!(
            meta.egress, None,
            "older controllers must see an offline env"
        );
        assert_eq!(meta.wanted_egress.as_deref(), Some("gog"));
        assert_eq!(agent.effective_egress_mode(&meta), None);
        assert_eq!(v["network"]["mode"], "off");
        assert_eq!(v["network"]["wanted"], "gog");
        assert_eq!(v["internet"]["state"], "waiting_for_person");
        assert_eq!(v["internet"]["vendor"], "gog");
        let req_id = v["internet"]["request"].as_str().unwrap().to_string();
        let reqs = store.requests_json().unwrap();
        let reqs_arr = reqs["requests"].as_array().unwrap();
        assert_eq!(reqs_arr.len(), 1);
        assert_eq!(reqs_arr[0]["kind"], "internet");
        assert_eq!(reqs_arr[0]["vendor"], "gog");

        // A whole-internet grant must NOT turn on a vendor mode by itself.
        let whole_grant = store.add_device(&id, "internet", None, "cli").unwrap();
        assert!(!agent.vendor_allowed(&agent.meta(&id).unwrap(), "gog"));
        let still_wait = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(still_wait["state"], "waiting_for_person");
        assert_eq!(still_wait["vendor"], "gog");
        assert_eq!(agent.meta(&id).unwrap().egress, None);
        store.revoke_any(&whole_grant.id).unwrap();

        // Approving the GOG request grants ONLY GOG (never whole internet or another vendor).
        let approved = store.approve(&req_id).unwrap();
        let gog_grant_id = approved["id"].as_str().unwrap().to_string();
        assert!(agent.vendor_allowed(&agent.meta(&id).unwrap(), "gog"));
        assert!(!agent.vendor_allowed(&agent.meta(&id).unwrap(), "epic"));
        assert!(!agent.internet_allowed(&agent.meta(&id).unwrap()));

        // Next network_set puts the wanted vendor mode in force.
        let activated = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(activated["changed"], true);
        assert_eq!(activated["egress"]["mode"], "gog");
        assert_eq!(activated["network"]["mode"], "gog");
        let meta = agent.meta(&id).unwrap();
        assert_eq!(meta.egress.as_deref(), Some("gog"));
        assert_eq!(meta.wanted_egress, None);
        assert_eq!(
            agent.effective_egress_mode(&meta),
            Some(crate::egress::Mode::Gog)
        );

        // Revoking the GOG grant forces broker selection at start back to offline even though
        // the record still names "gog" (covers older records too).
        store.revoke_any(&gog_grant_id).unwrap();
        let meta_after = agent.meta(&id).unwrap();
        assert_eq!(meta_after.egress.as_deref(), Some("gog"));
        assert_eq!(agent.effective_egress_mode(&meta_after), None);

        // Denials are remembered per environment and vendor: denying epic refuses epic while
        // ubisoft can still be requested on the same environment.
        let v_epic = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": "b", "services": "wine", "egress": "epic"}),
        )
        .unwrap()
        .json;
        let epic_id = v_epic["env"].as_str().unwrap().to_string();
        let epic_req = v_epic["internet"]["request"].as_str().unwrap().to_string();
        store.deny(&epic_req).unwrap();
        assert!(matches!(
            agent.network_set(Some(&epic_id), true, None),
            Err(Error::PolicyViolation(_))
        ));
        let plain_id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let (ep2, _) = store
            .request_device_notifying_vendor(&plain_id, "internet", None, Some("epic"), "reach")
            .unwrap();
        store.deny(&ep2.id).unwrap();
        assert!(matches!(
            store.request_device_notifying_vendor(
                &plain_id,
                "internet",
                None,
                Some("epic"),
                "again"
            ),
            Err(Error::PolicyViolation(_))
        ));
        let (ubi_req, _) = store
            .request_device_notifying_vendor(&plain_id, "internet", None, Some("ubisoft"), "reach")
            .unwrap();
        assert_eq!(ubi_req.vendor.as_deref(), Some("ubisoft"));

        // Global setting and test setting both count as yes for vendor modes.
        agent.set_agent_internet_test(true);
        let v_test = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": "b", "services": "wine", "egress": "ea"}),
        )
        .unwrap()
        .json;
        let ea_id = v_test["env"].as_str().unwrap().to_string();
        assert_eq!(agent.meta(&ea_id).unwrap().egress.as_deref(), Some("ea"));
        assert_eq!(v_test["allowed_by"], "test setting");
        agent.set_agent_internet_test(false);
        assert_eq!(
            agent.effective_egress_mode(&agent.meta(&ea_id).unwrap()),
            None
        );
        crate::grants::set_agent_internet_setting(agent.home(), true).unwrap();
        assert_eq!(
            agent.effective_egress_mode(&agent.meta(&ea_id).unwrap()),
            Some(crate::egress::Mode::Ea)
        );

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review_high4_listed_env_never_online() {
        use std::os::unix::fs::PermissionsExt;

        let (root, _) = orphan_home("review-high4");
        let listed_base = "secret-tool-base";
        let d = root.join("engine/bases").join(listed_base);
        std::fs::create_dir_all(d.join("drive_c/windows")).unwrap();
        std::fs::copy(root.join("engine/bases/b/system.reg"), d.join("system.reg")).unwrap();

        // File an internet request on an agent env BEFORE the always-offline list exists, so we
        // can verify approve() and answer() refuse it once the list is added.
        let agent = open_fake(&root);
        agent.serve_agent();
        let pre_v = crate::mcp::dispatch(
            &agent,
            "env_create",
            &json!({"base": listed_base, "services": "wine", "network": "internet"}),
        )
        .unwrap()
        .json;
        let pre_id = pre_v["env"].as_str().unwrap().to_string();
        let pre_req = pre_v["internet"]["request"].as_str().unwrap().to_string();
        drop(agent);

        let list_path = root.join("home").join(crate::alwaysoffline::FILE);
        std::fs::write(&list_path, br#"{"words":["secret-tool"]}"#).unwrap();
        std::fs::set_permissions(&list_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let person = open_fake(&root);
        let store = crate::grants::Store::new(person.home());

        // Person AND agent are refused network/vendor/steam env_create on a listed base, naming
        // always-offline.json.
        for args in [
            json!({"base": listed_base, "services": "wine", "network": "internet"}),
            json!({"base": listed_base, "services": "wine", "egress": "gog"}),
            json!({"base": listed_base, "services": "wine", "egress": "steam"}),
        ] {
            let err = crate::mcp::dispatch(&person, "env_create", &args)
                .err()
                .expect("person env_create with network on listed base must be refused");
            assert!(
                matches!(&err, Error::PolicyViolation(m) if m.contains(crate::alwaysoffline::FILE)),
                "{args}: {err:?}"
            );
        }

        // Offline env_create succeeds; network_set internet:true is refused for the person too.
        let id = crate::mcp::dispatch(
            &person,
            "env_create",
            &json!({"base": listed_base, "services": "wine"}),
        )
        .unwrap()
        .json["env"]
            .as_str()
            .unwrap()
            .to_string();
        let ns_err = person.network_set(Some(&id), true, None).unwrap_err();
        assert!(
            matches!(&ns_err, Error::PolicyViolation(m) if m.contains(crate::alwaysoffline::FILE)),
            "{ns_err:?}"
        );

        // Even if the record is tampered with, global setting is on, and test setting is on,
        // policy_for and broker mode selection force offline.
        crate::grants::set_agent_internet_setting(person.home(), true).unwrap();
        person.set_agent_internet_test(true);
        let mut tampered = person.meta(&id).unwrap();
        tampered.egress = Some("internet".into());
        let pol = person.net_policy(&tampered);
        assert!(!pol.internet);
        assert!(!pol.lan);
        assert!(!pol.inbound);
        assert_eq!(person.effective_egress_mode(&tampered), None);
        tampered.egress = Some("gog".into());
        assert_eq!(person.effective_egress_mode(&tampered), None);

        // Requests and grants of kind internet (whole or vendor) are refused in request_device,
        // add_device, approve, and answer.
        for vendor in [None, Some("gog")] {
            assert!(matches!(
                store.request_device_notifying_vendor(&pre_id, "internet", None, vendor, "why"),
                Err(Error::PolicyViolation(ref m)) if m.contains(crate::alwaysoffline::FILE)
            ));
            assert!(matches!(
                store.add_device_narrowing_vendor(&pre_id, "internet", None, vendor, "cli"),
                Err(Error::PolicyViolation(ref m)) if m.contains(crate::alwaysoffline::FILE)
            ));
        }
        assert!(matches!(
            store.approve(&pre_req),
            Err(Error::PolicyViolation(ref m)) if m.contains(crate::alwaysoffline::FILE)
        ));
        assert!(matches!(
            store.answer_allow_statusbar(&pre_req),
            Err(Error::PolicyViolation(ref m)) if m.contains(crate::alwaysoffline::FILE)
        ));

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_tool_on_persons_env_is_refused_by_default_deny() {
        let (root, _) = orphan_home("default-deny-tool");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();

        // Any unknown or newly added tool name that names a person's env is refused by default
        // deny (never decided by a dangerous-tool list).
        let err = crate::mcp::check_person_env_gate(
            &agent,
            "brand_new_future_tool",
            &json!({"env": p_id}),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::NeedsGrant(_)),
            "expected NeedsGrant for unknown tool on person's env, got {err:?}"
        );
        // The same tool name on an agent-made env passes the gate.
        crate::mcp::check_person_env_gate(&agent, "brand_new_future_tool", &json!({"env": a_id}))
            .unwrap();

        // Every mutating env tool stays outside the read-only/self-gating allowlist.
        for mutating in [
            "run_windows_program",
            "install",
            "launch",
            "run",
            "stop",
            "click",
            "type",
            "key",
            "set_text",
            "menu",
            "close",
            "env_reset",
            "env_destroy",
            "env_snapshot",
            "env_restore",
            "app_rollback",
            "base_snapshot",
            "serial_attach",
            "serial_detach",
            "install_dependency",
            "fetch_installer",
            "profile_set",
            "store_guard",
        ] {
            assert!(
                !crate::mcp::AGENT_PERSON_ENV_ALLOWLIST.contains(&mutating),
                "mutating tool {mutating} must not be on AGENT_PERSON_ENV_ALLOWLIST"
            );
        }

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persons_no_wins_over_simultaneous_agent_call() {
        let (root, _) = orphan_home("net-race-deny");
        let home = root.join("home");
        let agent = open_fake(&root);
        agent.serve_agent();
        let id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let wait = agent.network_set(Some(&id), true, None).unwrap();
        assert_eq!(wait["state"], "waiting_for_person");
        let req_id = wait["request"].as_str().unwrap().to_string();

        // Thread 1 holds the per-env network lock and records the person's denial while Thread 2
        // (an agent) calls network_set(true) simultaneously: the person's "no" must win.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let home_for_holder = home.clone();
        let id_for_holder = id.clone();
        let req_for_holder = req_id.clone();
        let holder = std::thread::spawn(move || {
            with_env_net_lock(&home_for_holder, &id_for_holder, || {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                crate::grants::Store::new(&home_for_holder).deny(&req_for_holder)?;
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        let root_for_agent = root.clone();
        let id_for_agent = id.clone();
        let waiter = std::thread::spawn(move || {
            let a = open_fake(&root_for_agent);
            a.serve_agent();
            a.network_set(Some(&id_for_agent), true, None)
        });
        std::thread::sleep(Duration::from_millis(50));
        release_tx.send(()).unwrap();
        holder.join().unwrap();

        let agent_res = waiter.join().unwrap();
        assert!(
            matches!(agent_res, Err(Error::PolicyViolation(_))),
            "expected PolicyViolation after person's denial, got {agent_res:?}"
        );
        assert_eq!(agent.meta(&id).unwrap().egress, None);
        assert!(!crate::grants::Store::new(agent.home()).has_device(&id, "internet"));

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_base_ownership_and_person_default_base_refusal() {
        let (root, _) = orphan_home("base-owner-c");
        let bases_root = root.join("engine/bases");

        for reserved in [
            "win64-ref1-full",
            "WIN64-REF1-FULL",
            "win64-ref1-full-vcrun",
            "win64-ref1-full-dotnet48",
            "win64-ref1-full-vcrun-dotnet48",
            "WIN64-REF1-FULL-VCRUN-DOTNET48",
            "sample-settings-base",
            "SAMPLE-SETTINGS-BASE",
        ] {
            assert!(
                crate::recipebase::is_reserved_default_base(reserved),
                "{reserved} must be reserved"
            );
        }
        assert!(!crate::recipebase::is_reserved_default_base(
            "my-custom-base"
        ));

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_env = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        agent.base_snapshot(&a_env, "agent-own").unwrap();
        assert!(agent.base_is_agent("agent-own"));
        drop(agent);

        let person = open_fake(&root);
        // Pre-existing base with no owner record is accepted.
        assert!(!person.base_is_agent("b"));
        person.check_person_default_base("b").unwrap();

        // A base made from an agent's environment or an agent's base inherits the agent mark.
        let p_from_agent_base = person
            .env_create_with("agent-own", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        person
            .base_snapshot(&p_from_agent_base, "inherited-snap")
            .unwrap();
        assert!(person.base_is_agent("inherited-snap"));

        // If an agent-made base sits at DEFAULT_WINDOWS_BASE, setup and default env_create for
        // the person refuse it with a clear explanation and fix instructions.
        person
            .base_snapshot(&a_env, crate::setup::DEFAULT_WINDOWS_BASE)
            .unwrap();
        assert!(person.base_is_agent(crate::setup::DEFAULT_WINDOWS_BASE));
        let err = person
            .check_person_default_base(crate::setup::DEFAULT_WINDOWS_BASE)
            .unwrap_err();
        assert!(
            matches!(&err, Error::PolicyViolation(m) if m.contains("AI agent") && m.contains("vmmate setup windows")),
            "{err:?}"
        );
        // Provide a stub wineserver file so engine_check() passes and setup::run_windows reaches
        // check_person_default_base().
        std::fs::create_dir_all(root.join("engine/bin")).unwrap();
        std::fs::write(root.join("engine/bin/wineserver"), b"").unwrap();
        let setup_err = crate::setup::run_windows(
            &person,
            crate::setup::DEFAULT_WINDOWS_BASE,
            &crate::recipe::Cancel::new(),
            &|_| {},
        )
        .unwrap_err();
        assert_eq!(setup_err.kind, "policy_violation");
        assert!(setup_err.message.contains("vmmate setup windows"));
        let create_err = crate::mcp::dispatch(&person, "env_create", &json!({"services": "wine"}))
            .err()
            .expect("default env_create for person must refuse agent-made default base");
        assert!(matches!(create_err, Error::PolicyViolation(_)));

        // A damaged owner record fails closed.
        std::fs::write(bases_root.join(".owner").join("b.json"), b"{").unwrap();
        assert!(person.base_is_agent("b"));

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_share_revoke_gates_persons_env_grants_by_owner() {
        let (root, _) = orphan_home("share-revoke-h1");
        let person = open_fake(&root);
        let p_id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let store = crate::grants::Store::new(person.home());
        let p_lan = store.add_device(&p_id, "lan", None, "cli").unwrap();
        // Write a source grant record (no env) directly into sources.json.
        let src_id = "src-0000000000000001";
        write_durable(
            &person.home().join("sources.json"),
            serde_json::to_vec_pretty(&json!({
                "sources": [{
                    "id": src_id,
                    "path": root.to_string_lossy(),
                    "volume": "",
                    "file_id": 1,
                    "outputs": false,
                    "added_ms": 1,
                    "via": "cli",
                }]
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        // Write a mapped grant on the person's env into mapped-grants.json.
        let map_id = "map-0000000000000001";
        write_durable(
            &person.home().join("mapped-grants.json"),
            serde_json::to_vec_pretty(&json!({
                "grants": [{
                    "id": map_id,
                    "env": p_id,
                    "path": root.to_string_lossy(),
                    "volume": "",
                    "file_id": 1,
                    "is_dir": true,
                    "rw": false,
                    "mount": "D:",
                    "added_ms": 1,
                    "via": "cli",
                }],
                "tainted": [p_id],
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        drop(person);

        let agent = open_fake(&root);
        agent.serve_agent();
        let a_id = agent
            .env_create_with("b", Some("wine"), None, GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        let a_inet = store.add_device(&a_id, "internet", None, "cli").unwrap();

        // Without "use" on person's env: revoking person's lan or mapped grant is refused and
        // leaves the grants intact.
        let err_lan = crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": p_lan.id}))
            .err()
            .expect("agent revoking person's lan grant without use must be refused");
        assert!(matches!(err_lan, Error::NeedsGrant(_)), "{err_lan:?}");
        assert!(store.has_device(&p_id, "lan"));

        let err_map = crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": map_id}))
            .err()
            .expect("agent revoking person's mapped grant without use must be refused");
        assert!(matches!(err_map, Error::NeedsGrant(_)), "{err_map:?}");
        assert_eq!(
            store.grant_target(map_id).unwrap(),
            Some((p_id.clone(), "mapped".to_string()))
        );

        // Agent MAY revoke a source grant (no env) and a grant of its own agent-made env.
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": src_id})).unwrap();
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": a_inet.id})).unwrap();
        assert!(!store.has_device(&a_id, "internet"));

        // With "use" granted on person's env: agent may revoke person's grants AND may always
        // revoke its own "use" grant.
        let p_use = store.add_device(&p_id, "use", None, "cli").unwrap();
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": p_lan.id})).unwrap();
        assert!(!store.has_device(&p_id, "lan"));
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": map_id})).unwrap();
        crate::mcp::dispatch(&agent, "share_revoke", &json!({"id": p_use.id})).unwrap();
        assert!(!store.has_device(&p_id, "use"));

        drop(agent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn env_reset_keeps_switches_through_build_and_preserves_mid_reset_off() {
        let (root, _) = orphan_home("reset-net-h3");
        let person = open_fake(&root);
        let id = person
            .env_create_with("b", Some("wine"), Some("internet"), GuardAsk::default())
            .unwrap()["env"]
            .as_str()
            .unwrap()
            .to_string();
        person
            .network_set(Some(&id), false, Some("foo.exe"))
            .unwrap();

        let root_hook = root.clone();
        set_after_reset_build_write(move |env_id| {
            let p = open_fake(&root_hook);
            // The record written by build_env must already hold the pre-reset mode and switches.
            let mid = p.meta(env_id).unwrap();
            assert_eq!(mid.egress.as_deref(), Some("internet"));
            assert!(!mid.agent_created);
            assert!(mid.net.apps_off.contains(&"foo.exe".to_string()));
            assert!(mid.net.person_apps_off.contains(&"foo.exe".to_string()));
            // Simulate the person turning off the environment and another app mid-reset.
            p.network_set(Some(env_id), false, None).unwrap();
            p.network_set(Some(env_id), false, Some("bar.exe")).unwrap();
        });

        person.env_reset(&id).unwrap();

        let after = person.meta(&id).unwrap();
        assert_eq!(after.egress.as_deref(), Some("internet"));
        assert!(!after.agent_created);
        assert!(after.net.person_off);
        assert!(after.net.internet_off);
        assert!(after.net.person_apps_off.contains(&"foo.exe".to_string()));
        assert!(after.net.person_apps_off.contains(&"bar.exe".to_string()));
        assert!(after.net.apps_off.contains(&"foo.exe".to_string()));
        assert!(after.net.apps_off.contains(&"bar.exe".to_string()));
        let pol: Policy =
            serde_json::from_slice(&std::fs::read(person.egress_policy_path(&id)).unwrap())
                .unwrap();
        assert!(!pol.internet);
        assert!(pol.apps_off.contains(&"foo.exe".to_string()));
        assert!(pol.apps_off.contains(&"bar.exe".to_string()));

        drop(person);
        let _ = std::fs::remove_dir_all(&root);
    }
}
