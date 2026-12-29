//! One typed error enum for everything an agent can see. No catch-all variant:
//! every failure the controller can report has a name, so MCP clients can branch on it.

use std::fmt;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum Error {
    /// The macOS sandbox is missing or its self-test let a probe through. Nothing runs.
    SandboxUnavailable(String),
    /// The person cancelled the call (a runtime install before Open); what it did was undone.
    Cancelled(String),
    /// A path, argument or request that would escape confinement.
    PolicyViolation(String),
    /// An agent asked vmmate to read a Mac path the user has not shared (`share_request`).
    NeedsGrant(String),
    /// A Microsoft runtime component needs the person's agreement to Microsoft's license terms in
    /// the VMMate app before it can be downloaded or installed.
    NeedsConsent(String),
    /// The VMMate trial has ended and no licence key is saved; the person has to get a licence or
    /// enter a key in the VMMate app before Windows programs can start again.
    NeedsLicence(String),
    /// Another run or reset holds the environment.
    Busy(String),
    /// Unknown environment, run or window.
    NotFound(String),
    /// Nothing is running in the environment (a read that never starts it).
    NotRunning(String),
    /// The environment was destroyed while (or before) this call ran on it: the call
    /// stopped at its next check and started nothing in it (design 7A).
    Destroyed(String),
    /// The base bottle is running; cloning it could capture a half-written registry.
    BaseNotQuiesced(String),
    /// clonefile(2) or clone hygiene failed.
    CloneFailed(String),
    /// The engine (CrossOver/Wine) is not installed where expected.
    EngineMissing(String),
    /// The engine put up a gate VMMate must not click through (e.g. CrossOver's
    /// expired-evaluation dialog; carries the dialog text; licensing is never bypassed), or
    /// macOS refuses to start its loader (code signature or entitlements; carries the reason).
    EngineBlocked(String),
    /// The app exited before the caller expected; `report` holds the run id, gap
    /// analysis and log tail so the calling agent can decide what to fix.
    AppExitedEarly {
        code: Option<i64>,
        report: serde_json::Value,
    },
    /// The app or helper did not respond in time.
    AppUnresponsive(String),
    /// `run` hit its timeout: same kind as `AppUnresponsive`, plus a `report` with the
    /// run id, the console output so far and the engine log tail.
    RunTimedOut {
        message: String,
        report: serde_json::Value,
    },
    /// The in-bottle helper failed or returned malformed output.
    HelperFailed(String),
    /// A run or artifact would exceed its byte cap, or free space is below the reserve.
    DiskQuota(String),
    /// Invalid arguments from the caller (MCP or CLI).
    InvalidArgument(String),
    /// A downloaded installer does not hash to its recipe pin (the publisher released a
    /// new one at the same URL). Deleted; nothing ran.
    HashMismatch(String),
    /// A host-side installer download failed (no network, HTTP error, TLS).
    DownloadFailed(String),
    /// Filesystem or process I/O.
    Io { context: String, source: io::Error },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Stable machine-readable kind for MCP `structuredContent.error.kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::SandboxUnavailable(_) => "sandbox_unavailable",
            Error::Cancelled(_) => "cancelled",
            Error::PolicyViolation(_) => "policy_violation",
            Error::NeedsGrant(_) => "needs_grant",
            Error::NeedsConsent(_) => "needs_consent",
            Error::NeedsLicence(_) => "needs_license",
            Error::Busy(_) => "busy",
            Error::NotFound(_) => "not_found",
            Error::NotRunning(_) => "not_running",
            Error::Destroyed(_) => "env_destroyed",
            Error::BaseNotQuiesced(_) => "base_not_quiesced",
            Error::CloneFailed(_) => "clone_failed",
            Error::EngineMissing(_) => "engine_missing",
            Error::EngineBlocked(_) => "engine_blocked",
            Error::AppExitedEarly { .. } => "app_exited_early",
            Error::AppUnresponsive(_) | Error::RunTimedOut { .. } => "app_unresponsive",
            Error::HelperFailed(_) => "helper_failed",
            Error::DiskQuota(_) => "disk_quota",
            Error::InvalidArgument(_) => "invalid_argument",
            Error::HashMismatch(_) => "hash_mismatch",
            Error::DownloadFailed(_) => "download_failed",
            Error::Io { .. } => "io",
        }
    }

    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }

    pub fn io_path(what: &str, path: &Path, source: io::Error) -> Self {
        Error::Io {
            context: format!("{what} {}", path.display()),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::SandboxUnavailable(m) => write!(f, "sandbox unavailable: {m}"),
            Error::Cancelled(m) => write!(f, "{m}"),
            Error::PolicyViolation(m) => write!(f, "policy violation: {m}"),
            Error::NeedsGrant(m) => write!(f, "needs the user's grant: {m}"),
            Error::NeedsConsent(m) => write!(f, "{m}"),
            Error::NeedsLicence(m) => write!(f, "{m}"),
            Error::Busy(m) => write!(f, "busy: {m}"),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::NotRunning(m) => write!(f, "not running: {m}"),
            Error::Destroyed(id) => write!(f, "environment {id} was destroyed"),
            Error::BaseNotQuiesced(m) => write!(f, "base bottle is running: {m}"),
            Error::CloneFailed(m) => write!(f, "clone failed: {m}"),
            Error::EngineMissing(m) => write!(f, "engine missing: {m}"),
            Error::EngineBlocked(m) => write!(f, "engine blocked: {m}"),
            Error::AppExitedEarly { code: Some(c), .. } => {
                write!(f, "app exited early with code {c}")
            }
            Error::AppExitedEarly { code: None, .. } => {
                write!(
                    f,
                    "app exited early without an exit code (killed by a signal)"
                )
            }
            Error::AppUnresponsive(m) => write!(f, "app unresponsive: {m}"),
            Error::RunTimedOut { message, .. } => write!(f, "app unresponsive: {message}"),
            Error::HelperFailed(m) => write!(f, "helper failed: {m}"),
            Error::DiskQuota(m) => write!(f, "disk quota: {m}"),
            Error::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Error::HashMismatch(m) => write!(f, "{m}"),
            Error::DownloadFailed(m) => write!(f, "{m}"),
            Error::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
