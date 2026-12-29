//! vmmate's URL broker core (block U1, docs/designs/url-broker.md).
//!
//! A Windows app's link (ShellExecute of an https URL, an OAuth provider button, "forgot
//! password") reaches the environment's winebrowser. With `VMMATE_URL_BROKER=1` the controller
//! gives every process of the environment `VMMATE_URLBROKER=<port>`; the patched winebrowser then
//! connects TCP 127.0.0.1:<port>, which the environment's loopback namespace turns into the AF_UNIX
//! socket `<server dir>/lo/t4-<port>` ([`netns`]), and sends one [`wire`] request. The
//! controller's `__url-broker` process (outside the sandbox) answers it:
//!
//! - [`url::parse`] accepts only https URLs it reads exactly as a browser would, and rebuilds the
//!   string that is opened;
//! - [`policy::decide`] opens hosts of the environment's pinned launcher ([`launchers`]) at once,
//!   asks the person about every other host, and refuses the rest; [`policy::Limiter`] rate-limits;
//! - [`relay`] (Unix) carries a launcher's loopback sign-in callback (RFC 8252 §7.3) from the Mac
//!   browser to the environment's own namespace socket, and only to a socket of the environment's
//!   wineserver;
//! - [`signin`] picks the browser a launcher's sign-in opens in and says what is left for the
//!   person and whether the launcher got the sign-in back (block LS4);
//! - [`copy`] holds every sentence the person sees.
//!
//! Nothing here knows hosts: the controller passes the launcher's egress host list in.

pub mod cdhash;
pub mod copy;
pub mod launchers;
pub mod log;
pub mod netns;
pub mod policy;
mod punct;
#[cfg(unix)]
pub mod relay;
#[cfg(unix)]
pub mod server;
#[cfg(unix)]
pub mod signin;
pub mod testprofile;
pub mod tls;
pub mod url;
pub mod wire;
