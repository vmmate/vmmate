//! What the installed app must satisfy (the code requirement `codesign` checks): plain data,
//! built on every platform so the updater's configuration is; the check itself is macOS-only.

/// Developer ID Application leaf certificate marker.
const OID_DEVELOPER_ID_LEAF: &str = "1.2.840.113635.100.6.1.13";
/// Developer ID intermediate CA marker.
const OID_DEVELOPER_ID_CA: &str = "1.2.840.113635.100.6.2.6";

/// What the installed app must satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// The bundle identifier (`com.oleg.vmmate`).
    pub identifier: String,
    /// The Apple Developer team (`FK4W6G9MQH`). Empty only for the ad-hoc test policy.
    pub team_id: String,
    /// Signed with a Developer ID Application certificate chained to Apple.
    pub developer_id: bool,
    /// Notarized (ticket stapled or, with network, known to Apple).
    pub notarized: bool,
    /// The main executable carries the hardened runtime flag.
    pub hardened_runtime: bool,
    /// Whether Security may use the network (an online notarization or revocation lookup).
    pub network: bool,
}

impl Policy {
    /// The only policy the shipped app uses.
    pub fn release(identifier: &str, team_id: &str) -> Policy {
        Policy {
            identifier: identifier.into(),
            team_id: team_id.into(),
            developer_id: true,
            notarized: true,
            hardened_runtime: true,
            network: true,
        }
    }

    /// Local tests: the Developer ID signature and hardened runtime, but no notarization
    /// (nothing is submitted to Apple from a test) and no network.
    pub fn developer_id_test(identifier: &str, team_id: &str) -> Policy {
        Policy {
            notarized: false,
            network: false,
            ..Policy::release(identifier, team_id)
        }
    }

    /// The code requirement text this policy checks.
    pub fn requirement(&self) -> String {
        let mut r = format!("identifier \"{}\"", self.identifier);
        if self.developer_id {
            r.push_str(" and ");
            r.push_str(&developer_id_requirement());
        }
        if !self.team_id.is_empty() {
            r.push_str(&format!(
                " and certificate leaf[subject.OU] = \"{}\"",
                self.team_id
            ));
        }
        if self.notarized {
            r.push_str(" and notarized");
        }
        r
    }
}

/// Signed with a Developer ID Application certificate chained to Apple (the certificate
/// markers, as the release policy checks them).
pub fn developer_id_requirement() -> String {
    format!(
        "anchor apple generic and certificate 1[field.{OID_DEVELOPER_ID_CA}] exists and certificate leaf[field.{OID_DEVELOPER_ID_LEAF}] exists"
    )
}
