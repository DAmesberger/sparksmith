//! macOS Data Protection Keychain (`kSecUseDataProtectionKeychain = true`).
//!
//! Signed macOS builds with an embedded provisioning profile and
//! `keychain-access-groups` entitlement store secrets in the Secure
//! Enclave-backed Data Protection Keychain (Apple Technote TN3137), where
//! access is isolated strictly by signed entitlements and macOS never prompts
//! the user with legacy Login Keychain ACL dialogs.
//!
//! Unsigned local dev / `cargo test` binaries lack the entitlement and receive
//! `errSecMissingEntitlement` (`-34018`) or `errSecNotAvailable` (`-25291`);
//! callers fall back to `keyring` ONLY on [`ProtectedOutcome::MissingEntitlement`].
//! When Data Protection Keychain is available (`ProtectedOutcome::Available`),
//! callers MUST NOT fall back to the legacy Login Keychain even on `Ok(None)`,
//! otherwise startup would trigger a legacy ACL prompt.

/// `errSecItemNotFound` from `<Security/SecBase.h>`.
pub(crate) const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
/// `errSecMissingEntitlement` from `<Security/SecBase.h>`: unsigned or
/// non-entitled binaries cannot access the Data Protection Keychain.
pub(crate) const ERR_SEC_MISSING_ENTITLEMENT: i32 = -34018;
/// `errSecNotAvailable` from `<Security/SecBase.h>`: Data Protection Keychain
/// is unavailable in the current session (e.g. headless CI or test runner).
pub(crate) const ERR_SEC_NOT_AVAILABLE: i32 = -25291;

/// Result of a macOS Data Protection Keychain operation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProtectedOutcome<T> {
    /// Data Protection Keychain is available for this process; callers must
    /// return this result directly and must not probe the legacy Login Keychain.
    Available(Result<T, String>),
    /// This process lacks the entitlement (or Data Protection Keychain is
    /// unavailable in this session); callers may fall back to `keyring`.
    MissingEntitlement,
}

/// Classify a macOS Security.framework `OSStatus` error for a `get` lookup.
pub(crate) fn classify_get_error(code: i32, detail: &str) -> ProtectedOutcome<Option<String>> {
    match code {
        ERR_SEC_ITEM_NOT_FOUND => ProtectedOutcome::Available(Ok(None)),
        ERR_SEC_MISSING_ENTITLEMENT | ERR_SEC_NOT_AVAILABLE => ProtectedOutcome::MissingEntitlement,
        _ => ProtectedOutcome::Available(Err(format!("the system keychain: {detail}"))),
    }
}

/// Classify a macOS Security.framework `OSStatus` error for a `set` write.
pub(crate) fn classify_set_error(code: i32, detail: &str) -> ProtectedOutcome<()> {
    match code {
        ERR_SEC_MISSING_ENTITLEMENT | ERR_SEC_NOT_AVAILABLE => ProtectedOutcome::MissingEntitlement,
        _ => ProtectedOutcome::Available(Err(format!("the system keychain: {detail}"))),
    }
}

/// Classify a macOS Security.framework `OSStatus` error for a `delete` call.
pub(crate) fn classify_delete_error(code: i32, detail: &str) -> ProtectedOutcome<bool> {
    match code {
        ERR_SEC_ITEM_NOT_FOUND => ProtectedOutcome::Available(Ok(false)),
        ERR_SEC_MISSING_ENTITLEMENT | ERR_SEC_NOT_AVAILABLE => ProtectedOutcome::MissingEntitlement,
        _ => ProtectedOutcome::Available(Err(format!("the system keychain: {detail}"))),
    }
}

/// Resolve a Data Protection Keychain outcome, running `fallback` ONLY when
/// the binary lacks Data Protection Keychain entitlement.
pub(crate) fn resolve_or_fallback<T, E>(
    outcome: ProtectedOutcome<T>,
    map_err: impl FnOnce(String) -> E,
    fallback: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    match outcome {
        ProtectedOutcome::Available(Ok(value)) => Ok(value),
        ProtectedOutcome::Available(Err(msg)) => Err(map_err(msg)),
        ProtectedOutcome::MissingEntitlement => fallback(),
    }
}

#[cfg(target_os = "macos")]
fn protected_options(
    service: &str,
    account: &str,
) -> security_framework::passwords::PasswordOptions {
    let mut opts =
        security_framework::passwords::PasswordOptions::new_generic_password(service, account);
    opts.use_protected_keychain();
    opts
}

#[cfg(target_os = "macos")]
pub(crate) fn get(service: &str, account: &str) -> ProtectedOutcome<Option<String>> {
    let opts = protected_options(service, account);
    match security_framework::passwords::generic_password(opts) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => ProtectedOutcome::Available(Ok(Some(text))),
            Err(err) => ProtectedOutcome::Available(Err(format!(
                "the system keychain: stored secret is not UTF-8 ({err})"
            ))),
        },
        Err(err) => classify_get_error(err.code(), &err.to_string()),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn set(service: &str, account: &str, secret: &str) -> ProtectedOutcome<()> {
    let opts = protected_options(service, account);
    match security_framework::passwords::set_generic_password_options(secret.as_bytes(), opts) {
        Ok(()) => ProtectedOutcome::Available(Ok(())),
        Err(err) => classify_set_error(err.code(), &err.to_string()),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn delete(service: &str, account: &str) -> ProtectedOutcome<bool> {
    let opts = protected_options(service, account);
    match security_framework::passwords::delete_generic_password_options(opts) {
        Ok(()) => ProtectedOutcome::Available(Ok(true)),
        Err(err) => classify_delete_error(err.code(), &err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn status_codes_classify_correctly_for_get_set_and_delete() {
        assert_eq!(
            classify_get_error(ERR_SEC_ITEM_NOT_FOUND, "not found"),
            ProtectedOutcome::Available(Ok(None))
        );
        assert_eq!(
            classify_get_error(ERR_SEC_MISSING_ENTITLEMENT, "missing entitlement"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_get_error(ERR_SEC_NOT_AVAILABLE, "not available"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_get_error(-25293, "auth failed"),
            ProtectedOutcome::Available(Err("the system keychain: auth failed".to_owned()))
        );

        assert_eq!(
            classify_set_error(ERR_SEC_MISSING_ENTITLEMENT, "missing entitlement"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_set_error(ERR_SEC_NOT_AVAILABLE, "not available"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_set_error(-25299, "duplicate"),
            ProtectedOutcome::Available(Err("the system keychain: duplicate".to_owned()))
        );

        assert_eq!(
            classify_delete_error(ERR_SEC_ITEM_NOT_FOUND, "not found"),
            ProtectedOutcome::Available(Ok(false))
        );
        assert_eq!(
            classify_delete_error(ERR_SEC_MISSING_ENTITLEMENT, "missing entitlement"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_delete_error(ERR_SEC_NOT_AVAILABLE, "not available"),
            ProtectedOutcome::MissingEntitlement
        );
        assert_eq!(
            classify_delete_error(-128, "user canceled"),
            ProtectedOutcome::Available(Err("the system keychain: user canceled".to_owned()))
        );
    }

    #[test]
    fn resolve_or_fallback_only_invokes_legacy_on_missing_entitlement() {
        let fallback_calls = AtomicUsize::new(0);
        let legacy = || -> Result<Option<String>, String> {
            fallback_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some("legacy-secret".to_owned()))
        };

        // Signed app with missing entry MUST NOT probe legacy keyring.
        let missing = resolve_or_fallback(
            ProtectedOutcome::Available(Ok(None)),
            std::convert::identity,
            legacy,
        );
        assert_eq!(missing, Ok(None));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // Signed app with stored entry returns it without probing legacy keyring.
        let present = resolve_or_fallback(
            ProtectedOutcome::Available(Ok(Some("dpk-secret".to_owned()))),
            std::convert::identity,
            legacy,
        );
        assert_eq!(present, Ok(Some("dpk-secret".to_owned())));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // Signed app with hard error propagates error without probing legacy keyring.
        let hard_err = resolve_or_fallback(
            ProtectedOutcome::Available(Err("the system keychain: locked".to_owned())),
            std::convert::identity,
            legacy,
        );
        assert_eq!(hard_err, Err("the system keychain: locked".to_owned()));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // Unsigned binary without entitlement falls back transparently to legacy keyring.
        let fallback = resolve_or_fallback(
            ProtectedOutcome::MissingEntitlement,
            std::convert::identity,
            legacy,
        );
        assert_eq!(fallback, Ok(Some("legacy-secret".to_owned())));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }
}
