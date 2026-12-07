//! Ed25519 keys and signatures (RFC 8032), as a publisher and the registry
//! sign an entry manifest with them. Both are written as lower-case hex.
//!
//! The contract only verifies: a publisher's private key stays in the OS
//! keychain of the machine that made it, the registry's on the server, and
//! each signs with its own copy of the algorithm.
#[cfg(feature = "schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

use crate::ids::{hex, unhex};

macro_rules! hex_bytes {
    ($(#[$doc:meta])* $name:ident, $n:literal, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema", derive(JsonSchema))]
        #[serde(try_from = "String", into = "String")]
        #[cfg_attr(feature = "schema", schemars(with = "String"))]
        pub struct $name(pub [u8; $n]);

        impl $name {
            pub fn parse(text: &str) -> Option<Self> {
                unhex::<$n>(text).map(Self)
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&hex(&self.0))
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.to_string()
            }
        }
        impl TryFrom<String> for $name {
            type Error = String;
            fn try_from(text: String) -> std::result::Result<Self, String> {
                Self::parse(&text).ok_or_else(|| {
                    format!("{} must be {} lower-case hex digits", $what, $n * 2)
                })
            }
        }
    };
}

hex_bytes!(
    /// An Ed25519 public key: 64 hex digits.
    Ed25519Key,
    32,
    "an Ed25519 public key"
);
hex_bytes!(
    /// An Ed25519 signature: 128 hex digits.
    Ed25519Signature,
    64,
    "an Ed25519 signature"
);

/// Whether `signature` is `key`'s over exactly `message` (strict
/// verification: no small-order key, no malleable signature).
pub fn verify(key: &Ed25519Key, message: &[u8], signature: &Ed25519Signature) -> bool {
    let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&key.0) else {
        return false;
    };
    let signature = ed25519_dalek::Signature::from_bytes(&signature.0);
    key.verify_strict(message, &signature).is_ok()
}

/// The public key and signature of a test seed; tests only.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn sign_for_test(seed: [u8; 32], message: &[u8]) -> (Ed25519Key, Ed25519Signature) {
    use ed25519_dalek::Signer;
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    (
        Ed25519Key(key.verifying_key().to_bytes()),
        Ed25519Signature(key.sign(message).to_bytes()),
    )
}
