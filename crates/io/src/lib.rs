//! File effects for Sparksmith documents: bounded reads, atomic writes and crash
//! recovery. Document meaning and version rules stay in
//! `sparksmith_core::format`; this crate moves bytes safely and holds the
//! converter chain for older format versions ([`convert`]).
pub mod artwork;
pub mod assembly_link;
pub mod fab_drawings;
pub mod fab_order;
pub mod fab_stackups;
pub mod fabrication;
pub mod fabricators;
pub mod generated;
pub mod generator_bundle;
pub mod help;
pub mod interface;
pub mod kicad_files;
pub mod library_folder;
pub mod library_folder_index;
pub mod materials;
pub mod new_project;
pub mod odb_archive;
pub mod pdf;
pub mod persistence;
pub mod plugin_approvals;
pub mod project_models;
pub mod recovery;
pub mod registry_mirror;
pub mod rule_profiles;
pub mod schematic_pdf;
pub mod settings;
pub mod shipped;
pub mod standards;
pub mod supply_cache;

pub use persistence::container::{
    check_single_board_sync, encode_board_container_bytes, encode_container_bytes,
    encode_multi_board_container_bytes, encode_single_board_sync_bytes,
};
pub use persistence::{
    Conflict, DiskIdentity, InUse, ProjectThumbnail, SavedDocument, SavedMultiBoardDocument,
    THUMBNAIL_JSON_PATH, THUMBNAIL_PNG_PATH, UnsavedCopy, WriteProtected,
    create_multi_board_project_folder, create_project, create_project_folder,
    open_multi_board_project, open_project, open_project_compat, read_multi_board_project,
    read_project, read_project_compat, read_project_thumbnail, same_file, save_document,
    save_multi_board_document, save_multi_board_project, save_multi_board_project_folder,
    save_multi_board_project_over, save_project, save_project_folder, write_multi_board_project,
    write_multi_board_project_folder, write_project, write_project_folder, write_project_thumbnail,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Document(#[from] sparksmith_core::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    TooLarge(String),
    /// A file or publication commit was written, but completion or synchronization
    /// failed. A committed publication may need recovery; power-loss durability
    /// may be unconfirmed. This does not promise that existing files are unchanged.
    #[error("{0}")]
    Unsynced(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A save found its file changed on disk since it was opened; both
    /// versions are kept ([`persistence::Conflict`]).
    #[error(
        "{} changed on disk since it was opened (another window or program saved it). Your version was saved as {}; both are kept.",
        .0.path.display(),
        .0.kept.display()
    )]
    Conflict(Box<persistence::Conflict>),
    /// A save could not replace its file: another program has it open.
    #[error("{0}")]
    InUse(Box<persistence::InUse>),
    /// A save or an export did not replace a file, which is write-protected;
    /// nothing was written.
    #[error(
        "{} is write-protected and was not replaced. Choose another name, or make it writable and try again.",
        .0.display()
    )]
    WriteProtected(std::path::PathBuf),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Document(error) => error.code(),
            Self::Invalid(_) => "invalid_input",
            Self::TooLarge(_) => "limit_exceeded",
            Self::Unsynced(_) => "written_unsynced",
            Self::Io(_) => "io_error",
            Self::Json(_) => "malformed_file",
            Self::Conflict(_) => "file_conflict",
            Self::InUse(_) => "file_in_use",
            Self::WriteProtected(_) => "file_write_protected",
        }
    }
    pub fn diagnostic(&self) -> sparksmith_core::Diagnostic {
        match self {
            Self::Document(error) => error.diagnostic(),
            other => sparksmith_core::Diagnostic {
                code: other.code().into(),
                rule: None,
                message: other.to_string(),
                expected_revision: None,
                actual_revision: None,
            },
        }
    }
}

/// A parts-contract refusal as io's.
impl From<sparksmith_hub_contract::Error> for Error {
    fn from(error: sparksmith_hub_contract::Error) -> Self {
        use sparksmith_hub_contract::Error as Contract;
        match error {
            Contract::TooLarge(message) => Self::TooLarge(message),
            Contract::Invalid(message) => Self::Invalid(message),
            Contract::Unreadable(error) => Self::Json(error),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
