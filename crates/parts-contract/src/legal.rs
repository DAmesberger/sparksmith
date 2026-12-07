//! Reports and an account's data: the legal notice anyone can send about a
//! part or a shared project (EU Digital Services Act, Art. 16), the lighter
//! report of wrong part data, and the export of everything stored for an
//! account (GDPR, Art. 15 and 20).
use crate::account::Account;
use crate::limits::{MAX_EMAIL, MAX_REASON, MAX_REPORTER_NAME};
use crate::project::{OwnerRevision, ProjectRef};
use crate::publish::{EntryId, EntryRef, PartRow, PublisherKey, Text, Visibility};
use serde::{Deserialize, Serialize};

/// The `format` of an [`AccountExport`].
pub const EXPORT_FORMAT: u32 = 1;

/// What a report is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reported {
    /// An entry, or one version of it.
    Part {
        id: EntryId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<crate::publish::EntryVersion>,
    },
    /// A shared project.
    Project { project: ProjectRef },
}

/// `POST /v1/reports`: a legal notice. Anyone may send one, signed in or
/// not; the reporter's name and email are required, and the reporter gets
/// a receipt and the decision by email.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub reported: Reported,
    /// Why the content is illegal or infringing, and where in it.
    pub reason: Text<MAX_REASON>,
    pub reporter_name: Text<MAX_REPORTER_NAME>,
    pub reporter_email: Text<MAX_EMAIL>,
    /// The reporter states the notice is accurate and complete to their
    /// best knowledge (Art. 16(2)(d)); a server refuses `false`.
    pub good_faith: bool,
}

/// `POST /v1/reports/data`: wrong part data (a pin, a value), for the
/// review queue; not a legal notice. Needs a sign-in. An entry a registry
/// serves from a library folder, not published by version, is reported as
/// version `0.0.0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataReport {
    pub part: EntryRef,
    pub reason: Text<MAX_REASON>,
}

/// The reply to either report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportReceipt {
    /// The report's id, as mails about it name it.
    pub id: Text<64>,
    /// Seconds since the Unix epoch.
    pub received_at: u64,
}

/// One project in an export, with its whole history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedProject {
    pub project: ProjectRef,
    pub visibility: Visibility,
    /// Newest first. The files are fetched by their own route.
    pub revisions: Vec<OwnerRevision>,
}

/// `GET /v1/account/export`: everything stored for the account, as data;
/// the part and project files themselves are fetched by their routes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountExport {
    /// [`EXPORT_FORMAT`].
    pub format: u32,
    pub account: Account,
    pub parts: Vec<PartRow>,
    pub projects: Vec<ExportedProject>,
    /// Notices sent while signed in to the account.
    pub notices: Vec<Notice>,
    pub data_reports: Vec<DataReport>,
    /// Every key the account's publisher has had (1.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publisher_keys: Vec<PublisherKey>,
    /// The apps signed in to the account (1.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<ConnectedApp>,
    /// Where each part version's own files are fetched, as route targets
    /// on the same server (1.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_files: Vec<PartFiles>,
}

/// An app signed in to the account, in an [`AccountExport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedApp {
    /// The name it signed in under.
    pub name: Text<{ crate::limits::MAX_CLIENT_NAME }>,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<u64>,
}

/// The route targets of one part version's files, in an [`AccountExport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartFiles {
    pub part: EntryRef,
    /// `GET /v1/entries/{publisher}/{name}/{version}/manifest`.
    pub manifest: String,
    /// `GET /v1/bundles/{lineage}/{revision}`: its records and assets;
    /// absent for a version the gate did not pass, or one removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
}
