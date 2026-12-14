//! How the macOS package is signed, read from the environment: a Developer ID
//! identity (either a `.p12` certificate signed headlessly via `rcodesign` in
//! CI, or an identity in a macOS Keychain for local builds) and App Store
//! Connect API credentials for notarization. Without an identity
//! the package is signed ad hoc, as every arm64 program must be, so a local
//! build needs nothing. `SPARKSMITH_MAC_SIGNING=required` (the release
//! workflow's setting) refuses a build that lacks any of them, naming what is
//! missing, instead of shipping an ad hoc package. Only the names of files and
//! of the identity pass through here; no secret does.
//!
//! The hardened runtime is on, with no runtime exceptions: the app runs
//! generator modules in wasmi, an interpreter (no JIT, so neither `allow-jit`
//! nor `allow-unsigned-executable-memory`), draws with Metal through wgpu (no
//! Vulkan loader on macOS, so no `disable-library-validation`), loads no
//! library but the system's, and is not sandboxed (no file, network or
//! camera entitlement applies). When `SPARKSMITH_MAC_PROVISIONING_PROFILE` is
//! set, the profile is embedded at `Contents/embedded.provisionprofile` and
//! only the minimal Data Protection Keychain entitlements
//! (`com.apple.application-identifier`, `com.apple.developer.team-identifier`,
//! `keychain-access-groups`) are signed into the app and its executables.
//!
//! Built into the macOS xtask, and into tests everywhere: the decisions are
//! checked on every machine, the commands run only on a Mac.
use crate::Result;

/// The identity we sign with: ad hoc, a macOS Keychain Developer ID, or a
/// `.p12` file signed headlessly via `rcodesign` (no Keychain / `securityd`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Identity {
    AdHoc,
    /// The identity's name or SHA-1 hash, and the keychain it is in (none:
    /// the search list).
    DeveloperId {
        name: String,
        keychain: Option<String>,
    },
    /// A `.p12` certificate + password file signed directly with `rcodesign`.
    P12File {
        rcodesign: String,
        p12_file: String,
        password_file: String,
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
    pub provisioning_profile: Option<String>,
}

pub(super) const IDENTITY: &str = "SPARKSMITH_MAC_IDENTITY";
pub(super) const KEYCHAIN: &str = "SPARKSMITH_MAC_KEYCHAIN";
pub(super) const P12_FILE: &str = "SPARKSMITH_MAC_P12";
pub(super) const P12_PASSWORD_FILE: &str = "SPARKSMITH_MAC_P12_PASSWORD_FILE";
pub(super) const RCODESIGN: &str = "SPARKSMITH_MAC_RCODESIGN";
pub(super) const PROVISIONING_PROFILE: &str = "SPARKSMITH_MAC_PROVISIONING_PROFILE";
pub(super) const NOTARY_KEY: &str = "SPARKSMITH_NOTARY_KEY";
pub(super) const NOTARY_KEY_ID: &str = "SPARKSMITH_NOTARY_KEY_ID";
pub(super) const NOTARY_ISSUER: &str = "SPARKSMITH_NOTARY_ISSUER";
pub(super) const REQUIRED: &str = "SPARKSMITH_MAC_SIGNING";

/// Entitlements extracted from a Developer ID `.provisionprofile` CMS file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProfileEntitlements {
    pub application_identifier: String,
    pub team_identifier: String,
}

impl ProfileEntitlements {
    /// Render a clean `entitlements.plist` containing ONLY the three keys
    /// needed for macOS Data Protection Keychain isolation.
    pub(super) fn render_plist(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
               <key>com.apple.application-identifier</key>\n\
               <string>{app_id}</string>\n\
               <key>com.apple.developer.team-identifier</key>\n\
               <string>{team_id}</string>\n\
               <key>keychain-access-groups</key>\n\
               <array>\n\
                 <string>{app_id}</string>\n\
               </array>\n\
             </dict>\n\
             </plist>\n",
            app_id = self.application_identifier,
            team_id = self.team_identifier,
        )
    }
}

const APPLE_TIMESTAMP_URL: &str = "http://timestamp.apple.com/ts01";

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
        let p12 = match (get(P12_FILE), get(P12_PASSWORD_FILE)) {
            (Some(p12_file), Some(password_file)) => Some(Identity::P12File {
                rcodesign: get(RCODESIGN).unwrap_or_else(|| "rcodesign".to_owned()),
                p12_file,
                password_file,
            }),
            (Some(_), None) => {
                return Err(format!(
                    "{P12_FILE} and {P12_PASSWORD_FILE} must be set together; \
                     {P12_PASSWORD_FILE} is missing"
                )
                .into());
            }
            (None, Some(_)) => {
                return Err(format!(
                    "{P12_FILE} and {P12_PASSWORD_FILE} must be set together; \
                     {P12_FILE} is missing"
                )
                .into());
            }
            (None, None) => None,
        };
        let has_identity = p12.is_some() || get(IDENTITY).is_some();
        let notary_parts = [NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER].map(|name| (name, get(name)));
        let mut missing: Vec<&str> = Vec::new();
        if !has_identity {
            missing.push(IDENTITY);
        }
        missing.extend(
            notary_parts
                .iter()
                .filter(|(_, value)| value.is_none())
                .map(|(name, _)| *name),
        );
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
                let missing_notary: Vec<&str> = notary_parts
                    .iter()
                    .filter(|(_, value)| value.is_none())
                    .map(|(name, _)| *name)
                    .collect();
                return Err(format!(
                    "notarization needs {NOTARY_KEY}, {NOTARY_KEY_ID} and {NOTARY_ISSUER} \
                     together; {} {} missing",
                    missing_notary.join(", "),
                    if missing_notary.len() == 1 {
                        "is"
                    } else {
                        "are"
                    }
                )
                .into());
            }
        };
        let identity = if let Some(p12) = p12 {
            p12
        } else {
            match get(IDENTITY) {
                Some(name) => Identity::DeveloperId {
                    name,
                    keychain: get(KEYCHAIN),
                },
                None if notary.is_some() => {
                    return Err(format!(
                        "notarization needs a Developer ID: {IDENTITY} (or {P12_FILE} and \
                         {P12_PASSWORD_FILE}) is not set"
                    )
                    .into());
                }
                None => Identity::AdHoc,
            }
        };
        let provisioning_profile = get(PROVISIONING_PROFILE);
        if provisioning_profile.is_some()
            && !matches!(
                identity,
                Identity::DeveloperId { .. } | Identity::P12File { .. }
            )
        {
            return Err(format!(
                "{PROVISIONING_PROFILE} needs a Developer ID: {IDENTITY} (or {P12_FILE} and \
                 {P12_PASSWORD_FILE}) is not set"
            )
            .into());
        }
        Ok(Self {
            identity,
            notary,
            provisioning_profile,
        })
    }

    /// `codesign`'s arguments before the path: Developer ID with the hardened
    /// runtime and a secure timestamp (`runtime`: a program or the app; a disk
    /// image has no runtime), or ad hoc. Empty when signing uses `rcodesign`
    /// ([`Self::rcodesign_args`]).
    ///
    /// When `runtime` is true and `entitlements` is `Some(path)`, passes
    /// `--entitlements <path>`; disk images (`runtime == false`) never receive
    /// entitlements.
    pub(super) fn codesign_args(&self, runtime: bool, entitlements: Option<&str>) -> Vec<String> {
        let mut args = vec!["--force".to_owned()];
        match &self.identity {
            Identity::AdHoc => args.extend(["--sign".to_owned(), "-".to_owned()]),
            Identity::DeveloperId { name, keychain } => {
                if runtime {
                    args.extend(["--options".to_owned(), "runtime".to_owned()]);
                    if let Some(path) = entitlements {
                        args.extend(["--entitlements".to_owned(), path.to_owned()]);
                    }
                }
                args.push("--timestamp".to_owned());
                if let Some(keychain) = keychain {
                    args.extend(["--keychain".to_owned(), keychain.clone()]);
                }
                args.extend(["--sign".to_owned(), name.clone()]);
            }
            Identity::P12File { .. } => return Vec::new(),
        }
        args
    }

    /// `rcodesign` binary and arguments before the path when signing directly
    /// from a `.p12` file without macOS Keychain / `securityd`.
    ///
    /// When `runtime` is true (a Mach-O program or `.app` bundle), enables the
    /// hardened runtime on the target and all nested Mach-O binaries
    /// (`--code-signature-flags runtime --for-notarization`) with Apple's
    /// RFC 3161 timestamp server, plus `--entitlements-xml-path <path>` when
    /// `entitlements` is `Some(path)`. When `runtime` is false (a `.dmg` disk
    /// image), signs with the Developer ID certificate and Apple's timestamp
    /// server without hardened runtime flags or entitlements.
    pub(super) fn rcodesign_args(
        &self,
        runtime: bool,
        entitlements: Option<&str>,
    ) -> Option<(String, Vec<String>)> {
        let Identity::P12File {
            rcodesign,
            p12_file,
            password_file,
        } = &self.identity
        else {
            return None;
        };
        let mut args = vec![
            "sign".to_owned(),
            "--p12-file".to_owned(),
            p12_file.clone(),
            "--p12-password-file".to_owned(),
            password_file.clone(),
            "--timestamp-url".to_owned(),
            APPLE_TIMESTAMP_URL.to_owned(),
        ];
        if runtime {
            args.extend([
                "--code-signature-flags".to_owned(),
                "runtime".to_owned(),
                "--for-notarization".to_owned(),
            ]);
            if let Some(path) = entitlements {
                args.extend(["--entitlements-xml-path".to_owned(), path.to_owned()]);
            }
        }
        Some((rcodesign.clone(), args))
    }

    /// Whether the package is signed with a Developer ID.
    pub(super) fn developer_id(&self) -> bool {
        matches!(
            self.identity,
            Identity::DeveloperId { .. } | Identity::P12File { .. }
        )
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

/// Extract and validate `ProfileEntitlements` from the raw bytes of an Apple
/// CMS-wrapped `.provisionprofile` file.
pub(super) fn extract_profile_entitlements(bytes: &[u8]) -> Result<ProfileEntitlements> {
    let start = find_subslice(bytes, b"<plist")
        .ok_or("provisioning profile does not contain a <plist> document")?;
    let end_rel = find_subslice(&bytes[start..], b"</plist>")
        .ok_or("provisioning profile has an unterminated <plist> document")?;
    let plist_bytes = &bytes[start..start + end_rel + b"</plist>".len()];
    let plist = std::str::from_utf8(plist_bytes)
        .map_err(|e| format!("provisioning profile plist is not valid UTF-8: {e}"))?;

    let entitlements_dict = plist_dict_block(plist, "Entitlements")
        .ok_or("provisioning profile plist has no <key>Entitlements</key> <dict>")?;
    let application_identifier =
        plist_dict_string(entitlements_dict, "com.apple.application-identifier").ok_or(
            "provisioning profile Entitlements has no com.apple.application-identifier string",
        )?;
    let team_identifier = plist_dict_string(
        entitlements_dict,
        "com.apple.developer.team-identifier",
    )
    .or_else(|| plist_array_first_string(plist, "TeamIdentifier"))
    .ok_or(
        "provisioning profile has neither com.apple.developer.team-identifier nor TeamIdentifier",
    )?;

    let bundle_id = sparksmith_core::product::BUNDLE_ID;
    let expected_suffix = format!(".{bundle_id}");
    let prefix = application_identifier
        .strip_suffix(&expected_suffix)
        .ok_or_else(|| {
            format!(
                "provisioning profile com.apple.application-identifier {application_identifier:?} \
                 does not end with {expected_suffix:?}"
            )
        })?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!(
            "provisioning profile com.apple.application-identifier {application_identifier:?} \
             has an invalid prefix {prefix:?}"
        )
        .into());
    }
    if team_identifier.is_empty() || !team_identifier.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(
            format!("provisioning profile team identifier {team_identifier:?} is invalid").into(),
        );
    }

    Ok(ProfileEntitlements {
        application_identifier,
        team_identifier,
    })
}

/// Verify that `codesign -d --entitlements :- <app>` output contains the
/// expected Data Protection Keychain entitlements.
pub(super) fn verify_entitlements_output(xml: &str, expected: &ProfileEntitlements) -> Result<()> {
    for needle in [
        "keychain-access-groups",
        "com.apple.application-identifier",
        expected.application_identifier.as_str(),
    ] {
        if !xml.contains(needle) {
            return Err(
                format!("signed app entitlements are missing {needle:?}; got:\n{xml}").into(),
            );
        }
    }
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Extract the body of the `<dict>...</dict>` immediately following `<key>{key}</key>`.
fn plist_dict_block<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let tag = format!("<key>{key}</key>");
    let at = plist.find(&tag)?;
    let after_key = plist.get(at + tag.len()..)?.trim_start();
    let rest = after_key.strip_prefix("<dict>")?;
    let mut depth: usize = 1;
    let mut offset: usize = 0;
    while offset < rest.len() {
        let tail = rest.get(offset..)?;
        let next_lt = tail.find('<')?;
        let tag_start = offset + next_lt;
        let tag_tail = rest.get(tag_start..)?;
        if tag_tail.starts_with("<dict>") {
            depth += 1;
            offset = tag_start + "<dict>".len();
        } else if tag_tail.starts_with("</dict>") {
            depth -= 1;
            if depth == 0 {
                return rest.get(..tag_start);
            }
            offset = tag_start + "</dict>".len();
        } else {
            offset = tag_start + 1;
        }
    }
    None
}

/// Extract the `<string>...</string>` immediately following `<key>{key}</key>`.
fn plist_dict_string(dict_body: &str, key: &str) -> Option<String> {
    let tag = format!("<key>{key}</key>");
    let at = dict_body.find(&tag)?;
    let after_key = dict_body.get(at + tag.len()..)?.trim_start();
    let rest = after_key.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    let value = rest.get(..end)?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Extract the first `<string>...</string>` inside `<array>...</array>`
/// immediately following `<key>{key}</key>`.
fn plist_array_first_string(plist: &str, key: &str) -> Option<String> {
    let tag = format!("<key>{key}</key>");
    let at = plist.find(&tag)?;
    let after_key = plist.get(at + tag.len()..)?.trim_start();
    let rest = after_key.strip_prefix("<array>")?;
    let end_array = rest.find("</array>")?;
    let array_body = rest.get(..end_array)?;
    let open = array_body.find("<string>")? + "<string>".len();
    let tail = array_body.get(open..)?;
    let close = tail.find("</string>")?;
    let value = tail.get(..close)?.trim();
    (!value.is_empty()).then(|| value.to_owned())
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
        assert_eq!(signing.provisioning_profile, None);
        assert_eq!(
            signing.codesign_args(true, None),
            ["--force", "--sign", "-"]
        );
        assert!(!signing.developer_id());
        // GitHub passes a secret nobody set as an empty value.
        let mut empty: Vec<(&str, &str)> = ALL.iter().map(|(k, _)| (*k, "")).collect();
        empty.push((PROVISIONING_PROFILE, ""));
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
            signing.codesign_args(true, None),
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
        assert!(
            !signing
                .codesign_args(false, Some("/tmp/entitlements.plist"))
                .contains(&"runtime".to_owned())
        );
        assert!(
            !signing
                .codesign_args(false, Some("/tmp/entitlements.plist"))
                .contains(&"--entitlements".to_owned())
        );
        let with_ent = signing.codesign_args(true, Some("/tmp/entitlements.plist"));
        assert!(with_ent.contains(&"--entitlements".to_owned()));
        assert!(with_ent.contains(&"/tmp/entitlements.plist".to_owned()));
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
                .codesign_args(true, None)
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

    const ALL_P12: [(&str, &str); 6] = [
        (P12_FILE, "/tmp/signing/certificate.p12"),
        (P12_PASSWORD_FILE, "/tmp/signing/p12-password"),
        (RCODESIGN, "/tmp/signing/bin/rcodesign"),
        (NOTARY_KEY, "/tmp/signing/AuthKey.p8"),
        (NOTARY_KEY_ID, "KEYID12345"),
        (NOTARY_ISSUER, "00000000-0000-0000-0000-000000000000"),
    ];

    /// Headless `.p12` signing via `rcodesign`: custom binary path, hardened
    /// runtime + `--for-notarization` for binaries/bundles, timestamp-only for
    /// disk images, and notarization.
    #[test]
    fn p12_file_signs_with_rcodesign_and_notarizes() -> Result<()> {
        let mut required = ALL_P12.to_vec();
        required.push((REQUIRED, "required"));
        let signing = Signing::from(env(&required))?;
        assert!(signing.developer_id());
        assert!(signing.notary.is_some());
        assert_eq!(
            signing.identity,
            Identity::P12File {
                rcodesign: "/tmp/signing/bin/rcodesign".to_owned(),
                p12_file: "/tmp/signing/certificate.p12".to_owned(),
                password_file: "/tmp/signing/p12-password".to_owned(),
            }
        );

        let (bin, runtime_args) = signing.rcodesign_args(true, None).ok_or("rcodesign args")?;
        assert_eq!(bin, "/tmp/signing/bin/rcodesign");
        assert_eq!(
            runtime_args,
            [
                "sign",
                "--p12-file",
                "/tmp/signing/certificate.p12",
                "--p12-password-file",
                "/tmp/signing/p12-password",
                "--timestamp-url",
                "http://timestamp.apple.com/ts01",
                "--code-signature-flags",
                "runtime",
                "--for-notarization",
            ]
        );

        let (_, runtime_with_ent) = signing
            .rcodesign_args(true, Some("/tmp/work/entitlements.plist"))
            .ok_or("rcodesign args with entitlements")?;
        assert_eq!(
            runtime_with_ent,
            [
                "sign",
                "--p12-file",
                "/tmp/signing/certificate.p12",
                "--p12-password-file",
                "/tmp/signing/p12-password",
                "--timestamp-url",
                "http://timestamp.apple.com/ts01",
                "--code-signature-flags",
                "runtime",
                "--for-notarization",
                "--entitlements-xml-path",
                "/tmp/work/entitlements.plist",
            ]
        );

        let (bin, dmg_args) = signing
            .rcodesign_args(false, Some("/tmp/work/entitlements.plist"))
            .ok_or("rcodesign dmg args")?;
        assert_eq!(bin, "/tmp/signing/bin/rcodesign");
        assert_eq!(
            dmg_args,
            [
                "sign",
                "--p12-file",
                "/tmp/signing/certificate.p12",
                "--p12-password-file",
                "/tmp/signing/p12-password",
                "--timestamp-url",
                "http://timestamp.apple.com/ts01",
            ]
        );
        assert!(!dmg_args.contains(&"runtime".to_owned()));
        assert!(!dmg_args.contains(&"--for-notarization".to_owned()));
        assert!(!dmg_args.contains(&"--entitlements-xml-path".to_owned()));
        Ok(())
    }

    /// Default `rcodesign` binary name when `SPARKSMITH_MAC_RCODESIGN` is unset,
    /// and `rcodesign_args` returns `None` for AdHoc and Keychain DeveloperId.
    #[test]
    fn p12_file_defaults_rcodesign_binary_and_non_p12_returns_none() -> Result<()> {
        let signing = Signing::from(env(&ALL_P12[..2]))?;
        assert!(signing.developer_id());
        assert_eq!(signing.notary, None);
        let (bin, _) = signing.rcodesign_args(true, None).ok_or("rcodesign args")?;
        assert_eq!(bin, "rcodesign");

        assert_eq!(Signing::from(env(&[]))?.rcodesign_args(true, None), None);
        assert_eq!(Signing::from(env(&ALL))?.rcodesign_args(true, None), None);
        Ok(())
    }

    /// Setting only one of `SPARKSMITH_MAC_P12` or `SPARKSMITH_MAC_P12_PASSWORD_FILE`
    /// is refused with an error naming both variables.
    #[test]
    fn half_p12_pair_is_refused() -> Result<()> {
        let err_missing_pw = Signing::from(env(&[(P12_FILE, "/tmp/cert.p12")]))
            .err()
            .ok_or("refused")?
            .to_string();
        assert!(
            err_missing_pw.contains(P12_FILE) && err_missing_pw.contains(P12_PASSWORD_FILE),
            "{err_missing_pw}"
        );

        let err_missing_p12 = Signing::from(env(&[(P12_PASSWORD_FILE, "/tmp/pw")]))
            .err()
            .ok_or("refused")?
            .to_string();
        assert!(
            err_missing_p12.contains(P12_FILE) && err_missing_p12.contains(P12_PASSWORD_FILE),
            "{err_missing_p12}"
        );
        Ok(())
    }

    /// `SPARKSMITH_MAC_SIGNING=required` with `P12File` still enforces notary vars
    /// and does not falsely complain about `SPARKSMITH_MAC_IDENTITY`.
    #[test]
    fn p12_required_still_enforces_notary() -> Result<()> {
        let mut without_issuer = ALL_P12.to_vec();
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
        Ok(())
    }

    fn fake_cms_profile(plist_xml: &str) -> Vec<u8> {
        let mut bytes = vec![0x30, 0x82, 0x10, 0x00, 0x06, 0x09, 0x2a, 0x86, 0xff, 0xfe];
        bytes.extend_from_slice(plist_xml.as_bytes());
        bytes.extend_from_slice(&[0xa0, 0x82, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef]);
        bytes
    }

    #[test]
    fn extracts_entitlements_from_cms_provisionprofile_and_renders_clean_plist() -> Result<()> {
        let cms = fake_cms_profile(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>AppIDName</key>
  <string>Sparksmith</string>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.application-identifier</key>
    <string>TEAM123456.io.sparksmith.app</string>
    <key>keychain-access-groups</key>
    <array>
      <string>TEAM123456.*</string>
    </array>
    <key>com.apple.developer.team-identifier</key>
    <string>TEAM123456</string>
  </dict>
  <key>TeamIdentifier</key>
  <array>
    <string>TEAM123456</string>
  </array>
</dict>
</plist>"#,
        );

        let ent = extract_profile_entitlements(&cms)?;
        assert_eq!(
            ent,
            ProfileEntitlements {
                application_identifier: "TEAM123456.io.sparksmith.app".to_owned(),
                team_identifier: "TEAM123456".to_owned(),
            }
        );

        let rendered = ent.render_plist();
        assert_eq!(
            rendered,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
               <key>com.apple.application-identifier</key>\n\
               <string>TEAM123456.io.sparksmith.app</string>\n\
               <key>com.apple.developer.team-identifier</key>\n\
               <string>TEAM123456</string>\n\
               <key>keychain-access-groups</key>\n\
               <array>\n\
                 <string>TEAM123456.io.sparksmith.app</string>\n\
               </array>\n\
             </dict>\n\
             </plist>\n"
        );
        verify_entitlements_output(&rendered, &ent)?;
        Ok(())
    }

    #[test]
    fn extracts_team_identifier_from_top_level_array_fallback() -> Result<()> {
        let cms = fake_cms_profile(
            r#"<plist version="1.0">
<dict>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.application-identifier</key>
    <string>ABCDE98765.io.sparksmith.app</string>
  </dict>
  <key>TeamIdentifier</key>
  <array>
    <string>ABCDE98765</string>
  </array>
</dict>
</plist>"#,
        );
        let ent = extract_profile_entitlements(&cms)?;
        assert_eq!(ent.team_identifier, "ABCDE98765");
        assert_eq!(ent.application_identifier, "ABCDE98765.io.sparksmith.app");
        Ok(())
    }

    #[test]
    fn rejects_mismatched_bundle_id_or_wildcard_profile() {
        let wrong_bundle = fake_cms_profile(
            r#"<plist version="1.0"><dict>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.application-identifier</key>
    <string>TEAM123456.com.other.app</string>
    <key>com.apple.developer.team-identifier</key>
    <string>TEAM123456</string>
  </dict>
</dict></plist>"#,
        );
        assert!(extract_profile_entitlements(&wrong_bundle).is_err());

        let wildcard = fake_cms_profile(
            r#"<plist version="1.0"><dict>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.application-identifier</key>
    <string>TEAM123456.*</string>
    <key>com.apple.developer.team-identifier</key>
    <string>TEAM123456</string>
  </dict>
</dict></plist>"#,
        );
        assert!(extract_profile_entitlements(&wildcard).is_err());

        assert!(extract_profile_entitlements(b"not a plist").is_err());
    }

    #[test]
    fn provisioning_profile_env_requires_developer_id_and_attaches_to_signing() -> Result<()> {
        assert!(
            Signing::from(env(&[(
                PROVISIONING_PROFILE,
                "/tmp/embedded.provisionprofile"
            )]))
            .is_err()
        );

        let mut with_p12 = ALL_P12.to_vec();
        with_p12.push((PROVISIONING_PROFILE, "/tmp/embedded.provisionprofile"));
        let signing = Signing::from(env(&with_p12))?;
        assert_eq!(
            signing.provisioning_profile.as_deref(),
            Some("/tmp/embedded.provisionprofile")
        );
        Ok(())
    }

    #[test]
    fn verify_entitlements_output_rejects_missing_keychain_group() {
        let ent = ProfileEntitlements {
            application_identifier: "TEAM123456.io.sparksmith.app".to_owned(),
            team_identifier: "TEAM123456".to_owned(),
        };
        assert!(verify_entitlements_output("<plist><dict/></plist>", &ent).is_err());
    }
}
