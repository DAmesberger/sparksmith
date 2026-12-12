//! Errors. Every failure is a named variant; the crate never panics on bad input.
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum InferError {
    /// Reading a file failed.
    Io { path: String, detail: String },
    /// `model.json` is not valid JSON or misses a field.
    Manifest(String),
    /// `format` is not `sparkroute-infer-manifest`.
    UnknownFormat(String),
    /// `manifest_version` is not one this runtime implements.
    UnsupportedManifestVersion(u64),
    /// `contract_version` differs from the rasteriser's `CONTRACT_VERSION`.
    UnsupportedContractVersion { manifest: u64, runtime: u32 },
    /// `architecture.name` is not a known model family.
    UnknownArchitecture(String),
    /// The manifest asks for an export-time fold this runtime does not undo/expect.
    UnknownFold(String),
    /// Architecture hyper-parameters are out of the supported range.
    BadArchitecture(String),
    /// Input/output contract in the manifest differs from what the runtime implements.
    ContractMismatch(String),
    /// The weights file does not hash to `weights.sha256`.
    Sha256Mismatch { expected: String, actual: String },
    /// The safetensors container is malformed.
    Safetensors(String),
    /// A tensor the architecture needs is missing.
    MissingTensor(String),
    /// A tensor has the wrong shape or dtype.
    TensorShape {
        name: String,
        expected: Vec<usize>,
        actual: Vec<usize>,
    },
    /// A tensor in the file is not used by the architecture (config / file mismatch).
    UnexpectedTensor(String),
    /// A size bound was exceeded (file, tensor, batch, board region).
    TooLarge(String),
    /// Caller passed inputs of the wrong size.
    BadInput(String),
    /// No usable GPU adapter, or it lacks a needed capability.
    NoAdapter(String),
    /// wgpu reported a validation / out-of-memory / device-lost error.
    Gpu(String),
    /// The rasteriser refused the board / net / spec.
    Render(String),
    /// The requested net does not exist or has no pads.
    BadNet(String),
}

impl fmt::Display for InferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use InferError::*;
        match self {
            Io { path, detail } => write!(f, "{path}: {detail}"),
            Manifest(m) => write!(f, "bad manifest: {m}"),
            UnknownFormat(s) => write!(f, "unknown manifest format {s:?}"),
            UnsupportedManifestVersion(v) => write!(f, "unsupported manifest_version {v}"),
            UnsupportedContractVersion { manifest, runtime } => {
                write!(
                    f,
                    "manifest contract_version {manifest} is not implemented (runtime: 1 and {runtime})"
                )
            }
            UnknownArchitecture(s) => write!(f, "unknown architecture {s:?}"),
            UnknownFold(s) => write!(f, "unknown export fold {s:?}"),
            BadArchitecture(s) => write!(f, "unsupported architecture parameters: {s}"),
            ContractMismatch(s) => write!(f, "contract mismatch: {s}"),
            Sha256Mismatch { expected, actual } => {
                write!(f, "weights sha256 {actual} != manifest {expected}")
            }
            Safetensors(s) => write!(f, "safetensors: {s}"),
            MissingTensor(s) => write!(f, "missing tensor {s}"),
            TensorShape {
                name,
                expected,
                actual,
            } => write!(f, "tensor {name}: shape {actual:?}, expected {expected:?}"),
            UnexpectedTensor(s) => write!(
                f,
                "unexpected tensor {s} (weights do not match the architecture)"
            ),
            TooLarge(s) => write!(f, "size limit: {s}"),
            BadInput(s) => write!(f, "bad input: {s}"),
            NoAdapter(s) => write!(f, "no usable GPU adapter: {s}"),
            Gpu(s) => write!(f, "gpu: {s}"),
            Render(s) => write!(f, "render: {s}"),
            BadNet(s) => write!(f, "net: {s}"),
        }
    }
}

impl std::error::Error for InferError {}

pub type Result<T> = std::result::Result<T, InferError>;
