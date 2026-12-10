//! How the macOS package is signed, read from the environment: a Developer ID
//! identity (the release workflow imports it into a keychain of its own) and
//! App Store Connect API credentials for notarization. Without an identity
//! the package is signed ad hoc, as every arm64 program must be, so a local
//! build needs nothing. `SPARKSMITH_MAC_SIGNING=required` (the release
//! workflow's setting) refuses a build that lacks any of them, naming what is
//! missing, instead of shipping an ad hoc package. Only the names of files and
//! of the identity pass through here; no secret does.
//!
//! The hardened runtime is on, with no entitlements: the app runs generator
//! modules in wasmi, an interpreter (no JIT, so neither `allow-jit` nor
//! `allow-unsigned-executable-memory`), draws with Metal through wgpu (no
//! Vulkan loader on macOS, so no `disable-library-validation`), loads no
//! library but the system's, and is not sandboxed (no file, network or
//! camera entitlement applies).
//!
//! Built into the macOS xtask, and into tests everywhere: the decisions are
//! checked on every machine, the commands run only on a Mac.
use crate::Result;

/// The identity `codesign` signs with: a Developer ID, or ad hoc.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Identity {
    AdHoc,
    /// The identity's name or SHA-1 hash, and the keychain it is in (none:
    /// the search list).
    DeveloperId {
        name: String,
        keychain: Option<String>,
    },
}

/// App Store Connect API credentials for `notarytool`: the key file's path,
/// the key's id and its issuer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Notary {
    pub key: String,
    pub key_id: String,
    pub issuer: String,
}

/// How this package is signed and whether it is notarized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Signing {
    pub identity: Identity,
    pub notary: Option<Notary>,
}

pub(super) const IDENTITY: &str = "SPARKSMITH_MAC_IDENTITY";
pub(super) const KEYCHAIN: &str = "SPARKSMITH_MAC_KEYCHAIN";
pub(super) const NOTARY_KEY: &str = "SPARKSMITH_NOTARY_KEY";
pub(super) const NOTARY_KEY_ID: &str = "SPARKSMITH_NOTARY_KEY_ID";
pub(super) const NOTARY_ISSUER: &str = "SPARKSMITH_NOTARY_ISSUER";
pub(super) const REQUIRED: &str = "SPARKSMITH_MAC_SIGNING";

impl Signing {
    /// The signing `var` (the environment) asks for. An empty value counts as
    /// unset, as GitHub passes a secret nobody set.
    pub(super) fn from(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let required = match get(REQUIRED).as_deref() {
            None => false,
            Some("required") => true,
            Some(other) => {
                return Err(
                    format!("{REQUIRED} is {other:?}; the one value is \"required\"").into(),
                );
            }
        };
        let notary_parts = [NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER].map(|name| (name, get(name)));
        let missing: Vec<&str> = [(IDENTITY, get(IDENTITY))]
            .iter()
            .chain(notary_parts.iter())
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| *name)
            .collect();
        if required && !missing.is_empty() {
            return Err(format!(
                "{REQUIRED}=required, but {} {} not set: the package would not be signed with \
                 Developer ID and notarized",
                missing.join(", "),
                if missing.len() == 1 { "is" } else { "are" }
            )
            .into());
        }
        let notary = match notary_parts {
            [(_, Some(key)), (_, Some(key_id)), (_, Some(issuer))] => Some(Notary {
                key,
                key_id,
                issuer,
            }),
            [(_, None), (_, None), (_, None)] => None,
            _ => {
                return Err(format!(
                    "notarization needs {NOTARY_KEY}, {NOTARY_KEY_ID} and {NOTARY_ISSUER} \
                     together; {} {} missing",
                    missing.join(", "),
                    if missing.len() == 1 { "is" } else { "are" }
                )
                .into());
            }
        };
        let identity = match get(IDENTITY) {
            Some(name) => Identity::DeveloperId {
                name,
                keychain: get(KEYCHAIN),
            },
            None if notary.is_some() => {
                return Err(
                    format!("notarization needs a Developer ID: {IDENTITY} is not set").into(),
                );
            }
            None => Identity::AdHoc,
        };
        Ok(Self { identity, notary })
    }

    /// `codesign`'s arguments before the path: Developer ID with the hardened
    /// runtime and a secure timestamp (`runtime`: a program or the app; a disk
    /// image has no runtime), or ad hoc.
    pub(super) fn codesign_args(&self, runtime: bool) -> Vec<String> {
        let mut args = vec!["--force".to_owned()];
        match &self.identity {
            Identity::AdHoc => args.extend(["--sign".to_owned(), "-".to_owned()]),
            Identity::DeveloperId { name, keychain } => {
                if runtime {
                    args.extend(["--options".to_owned(), "runtime".to_owned()]);
                }
                args.push("--timestamp".to_owned());
                if let Some(keychain) = keychain {
                    args.extend(["--keychain".to_owned(), keychain.clone()]);
                }
                args.extend(["--sign".to_owned(), name.clone()]);
            }
        }
        args
    }

    /// Whether the package is signed with a Developer ID.
    pub(super) fn developer_id(&self) -> bool {
        matches!(self.identity, Identity::DeveloperId { .. })
    }
}

impl Notary {
    /// `xcrun`'s arguments to submit `file` and wait for Apple's verdict.
    pub(super) fn submit_args(&self, file: &str) -> Vec<String> {
        [
            "notarytool",
            "submit",
            file,
            "--key",
            &self.key,
            "--key-id",
            &self.key_id,
            "--issuer",
            &self.issuer,
            "--wait",
            "--output-format",
            "json",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// `xcrun`'s arguments for the log of submission `id`, written to `to`.
    pub(super) fn log_args(&self, id: &str, to: &str) -> Vec<String> {
        [
            "notarytool",
            "log",
            id,
            "--key",
            &self.key,
            "--key-id",
            &self.key_id,
            "--issuer",
            &self.issuer,
            to,
        ]
        .map(str::to_owned)
        .to_vec()
    }
}

/// Apple's verdict in `notarytool submit --output-format json`: the
/// submission's id, and `Ok` only when its status is `Accepted` (else the
/// status).
pub(super) fn verdict(json: &str) -> Result<(String, std::result::Result<(), String>)> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| format!("notarytool's answer is not JSON ({e}): {json}"))?;
    let id = value["id"].as_str().unwrap_or_default().to_owned();
    match value["status"].as_str() {
        Some("Accepted") => Ok((id, Ok(()))),
        Some(status) => Ok((id, Err(status.to_owned()))),
        None => Err(format!("notarytool's answer has no status: {json}").into()),
    }
}

/// Enrich a `codesign` failure message with an actionable hint when macOS
/// headless `launchd` sessions return `errSecInternalComponent`.
pub(super) fn diagnose_codesign_error(message: &str) -> String {
    if message.contains("errSecInternalComponent") {
        format!(
            "{message}\n\
             hint: macOS codesign returned errSecInternalComponent — on a self-hosted \
             runner (e.g. zeus / nix-darwin), ensure the runner's launchd plist sets \
             `<key>SessionCreate</key><true/>` (nix-darwin: `serviceConfig.SessionCreate = true;`) \
             and that the signing keychain is unlocked in the user search list (docs/releasing.md)."
        )
    } else {
        message.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    const ALL: [(&str, &str); 5] = [
        (IDENTITY, "Developer ID Application: Example (TEAM123456)"),
        (KEYCHAIN, "/tmp/signing.keychain-db"),
        (NOTARY_KEY, "/tmp/AuthKey.p8"),
        (NOTARY_KEY_ID, "KEYID12345"),
        (NOTARY_ISSUER, "00000000-0000-0000-0000-000000000000"),
    ];

    /// A local build, with nothing set, signs ad hoc as before.
    #[test]
    fn nothing_set_signs_ad_hoc() -> Result<()> {
        let signing = Signing::from(env(&[]))?;
        assert_eq!(signing.identity, Identity::AdHoc);
        assert_eq!(signing.notary, None);
        assert_eq!(signing.codesign_args(true), ["--force", "--sign", "-"]);
        assert!(!signing.developer_id());
        // GitHub passes a secret nobody set as an empty value.
        let empty: Vec<(&str, &str)> = ALL.iter().map(|(k, _)| (*k, "")).collect();
        assert_eq!(Signing::from(env(&empty))?, signing);
        Ok(())
    }

    /// With every value: Developer ID, the hardened runtime on programs and
    /// the app but not on the disk image, a timestamp, the job's keychain, and
    /// notarization.
    #[test]
    fn everything_set_signs_with_developer_id_and_notarizes() -> Result<()> {
        let signing = Signing::from(env(&ALL))?;
        assert!(signing.developer_id());
        assert_eq!(
            signing.codesign_args(true),
            [
                "--force",
                "--options",
                "runtime",
                "--timestamp",
                "--keychain",
                "/tmp/signing.keychain-db",
                "--sign",
                "Developer ID Application: Example (TEAM123456)"
            ]
        );
        assert!(!signing.codesign_args(false).contains(&"runtime".to_owned()));
        let notary = signing.notary.ok_or("notarized")?;
        let submit = notary.submit_args("a.dmg");
        assert_eq!(&submit[..3], ["notarytool", "submit", "a.dmg"]);
        assert!(submit.contains(&"--wait".to_owned()));
        let log = notary.log_args("abc", "log.json");
        assert_eq!(&log[..3], ["notarytool", "log", "abc"]);
        assert_eq!(log.last().map(String::as_str), Some("log.json"));
        Ok(())
    }

    /// The release workflow's `required` refuses a build that lacks any value,
    /// naming each; nothing ad hoc ships.
    #[test]
    fn required_refuses_what_is_missing_by_name() -> Result<()> {
        let refused = Signing::from(env(&[(REQUIRED, "required")]))
            .err()
            .ok_or("refused")?;
        let said = refused.to_string();
        for name in [IDENTITY, NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER] {
            assert!(said.contains(name), "{said}");
        }
        let mut without_issuer: Vec<(&str, &str)> = ALL.to_vec();
        without_issuer.retain(|(k, _)| *k != NOTARY_ISSUER);
        without_issuer.push((REQUIRED, "required"));
        let said = Signing::from(env(&without_issuer))
            .err()
            .ok_or("refused")?
            .to_string();
        assert!(
            said.contains(NOTARY_ISSUER) && !said.contains(IDENTITY),
            "{said}"
        );
        let mut all: Vec<(&str, &str)> = ALL.to_vec();
        all.push((REQUIRED, "required"));
        assert!(Signing::from(env(&all))?.notary.is_some());
        assert!(Signing::from(env(&[(REQUIRED, "yes")])).is_err());
        Ok(())
    }

    /// Part of the notary credentials, or notarization without an identity,
    /// is refused rather than half done; an identity alone signs without
    /// notarizing (a developer's own certificate).
    #[test]
    fn half_a_configuration_is_refused() -> Result<()> {
        assert!(Signing::from(env(&[(NOTARY_KEY, "/k.p8")])).is_err());
        let notary_only: Vec<(&str, &str)> = ALL[2..].to_vec();
        assert!(Signing::from(env(&notary_only)).is_err());
        let identity_only = Signing::from(env(&ALL[..1]))?;
        assert!(identity_only.developer_id());
        assert_eq!(identity_only.notary, None);
        assert!(
            !identity_only
                .codesign_args(true)
                .contains(&"--keychain".to_owned())
        );
        Ok(())
    }

    #[test]
    fn notarytool_verdicts_are_read() -> Result<()> {
        assert_eq!(
            verdict(r#"{"id":"abc","status":"Accepted","message":"ok"}"#)?,
            ("abc".to_owned(), Ok(()))
        );
        assert_eq!(
            verdict(r#"{"id":"abc","status":"Invalid"}"#)?,
            ("abc".to_owned(), Err("Invalid".to_owned()))
        );
        assert!(verdict("not json").is_err());
        assert!(verdict("{}").is_err());
        Ok(())
    }

    #[test]
    fn codesign_internal_component_error_surfaces_session_create_hint() {
        let enriched = diagnose_codesign_error("Sparksmith.app: errSecInternalComponent");
        assert!(enriched.contains("SessionCreate"));
        assert!(enriched.contains("errSecInternalComponent"));

        let plain = diagnose_codesign_error("no identity found");
        assert_eq!(plain, "no identity found");
    }
}
