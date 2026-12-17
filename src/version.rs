// SPDX-License-Identifier: GPL-2.0-or-later
//! `rbx-cli version`: what this binary is and what it can do.

use schemars::JsonSchema;
use serde::Serialize;

use crate::protocol::PROTOCOL_VERSION;

/// The rbxport commit every `rbl-*` dependency is pinned to. Must equal the
/// `rev` in Cargo.toml (a test checks).
pub const RBXPORT_REV: &str = "e69b807757a543d9ee61ea1779e6a9070057d23f";

/// The rbxport release `RBXPORT_REV` is tagged as (`v` + this). rbx-cli's
/// own major.minor follows it (tests check both).
pub const RBXPORT_VERSION: &str = "1.13.0";

/// Feature flags a caller can test for instead of comparing versions.
/// Only ever added to within one protocol version.
pub const CAPABILITIES: &[&str] = &[
    "usb.export",
    "usb.export.dryRun",
    "usb.export.analysis",
    "usb.export.analysisCache",
    "usb.export.deviceAnalysisReuse",
    "usb.export.beatGrid.beats",
    "usb.export.beatGrid.anchors",
    "usb.export.cues",
    "usb.export.artwork.embedded",
    "usb.export.artwork.file",
    "usb.export.convert",
    "usb.export.prune",
    "usb.export.deviceName",
    "usb.export.stdinCancel",
    "usb.export.stdinEofCancel",
    "usb.format.deviceLibrary",
    "usb.format.oneLibrary",
    "usb.inspect",
    "usb.verify",
    "devices.list",
    "devices.eject",
    "usb.export.conflictReasons",
    "usb.export.keepDeviceChanges",
    "usb.export.keptAndFailedItems",
    "usb.export.timingBreakdown",
    "link.serve",
    "link.serve.interface",
    "link.serve.analysis",
    "link.serve.cues",
    "link.serve.artwork",
    "link.serve.stdinCancel",
    "link.serve.stdinEofCancel",
];

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    pub name: &'static str,
    /// This CLI's semver version.
    pub version: &'static str,
    /// The wire protocol version (see docs/protocol.md).
    pub protocol: u32,
    /// The rbxport commit the `rbl-*` crates are built from.
    pub rbxport_rev: &'static str,
    /// The rbxport release that commit is tagged as (e.g. `1.13.0`).
    pub rbxport_version: &'static str,
    pub rbxport_repository: &'static str,
    /// Supported features; see docs/protocol.md.
    pub capabilities: Vec<&'static str>,
    /// `<os>-<arch>` of this build.
    pub target: String,
}

#[must_use]
pub fn info() -> VersionInfo {
    VersionInfo {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        protocol: PROTOCOL_VERSION,
        rbxport_rev: RBXPORT_REV,
        rbxport_version: RBXPORT_VERSION,
        rbxport_repository: "https://github.com/chrisle/rbxport",
        capabilities: CAPABILITIES.to_vec(),
        target: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
    }
}

#[must_use]
pub fn human(info: &VersionInfo) -> String {
    format!(
        "{} {} (protocol {}, rbxport {} {})",
        info.name,
        info.version,
        info.protocol,
        info.rbxport_version,
        &info.rbxport_rev[..12.min(info.rbxport_rev.len())]
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_rev_matches_cargo_toml() {
        let manifest = include_str!("../Cargo.toml");
        let pins: Vec<&str> = manifest
            .lines()
            .filter(|l| l.starts_with("rbl-"))
            .map(|l| {
                l.split("rev = \"")
                    .nth(1)
                    .and_then(|r| r.split('"').next())
                    .expect("a rev")
            })
            .collect();
        assert!(!pins.is_empty());
        assert!(pins.iter().all(|rev| *rev == RBXPORT_REV), "{pins:?}");
    }

    /// `RBXPORT_VERSION` is the version Cargo.lock resolved the pinned
    /// crates to, and rbx-cli's major.minor is rbxport's.
    #[test]
    fn the_rbxport_version_matches_the_lock_and_the_crate() {
        // Line by line, so a CRLF checkout reads the same.
        let lock = include_str!("../Cargo.lock");
        let locked = lock
            .split("[[package]]")
            .find(|p| p.lines().any(|l| l.trim_end() == "name = \"rbl-core\""))
            .and_then(|p| {
                p.lines()
                    .find_map(|l| l.trim_end().strip_prefix("version = \""))
            })
            .and_then(|v| v.strip_suffix('"'))
            .expect("rbl-core in Cargo.lock");
        assert_eq!(locked, RBXPORT_VERSION);
        let major_minor = |v: &str| v.splitn(3, '.').take(2).collect::<Vec<_>>().join(".");
        assert_eq!(
            major_minor(env!("CARGO_PKG_VERSION")),
            major_minor(RBXPORT_VERSION)
        );
    }
}
