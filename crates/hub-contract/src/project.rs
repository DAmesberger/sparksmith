//! Projects online: revisions of a saved `.sparksmith` file, the previews
//! the app makes when it syncs, the typed BOM and the share page's data
//! (`docs/parts-contract.md`, "Projects").
//!
//! A revision is named by the SHA-256 of the file's bytes and names its
//! parent; the server refuses one whose parent is not the project's latest
//! ([`crate::status::codes::PROJECT_DIVERGED`]), so nothing is overwritten.
use crate::e2ee::{E2eeEnvelope, ProjectE2eePolicy};
use crate::hash::base64_decode;
use crate::ids::ContentHash;
use crate::limits::{
    MAX_BOM_DESIGNATORS, MAX_BOM_LINES, MAX_BOM_VALUES, MAX_DESIGNATOR, MAX_ECO_PARENTS, MAX_LABEL,
    MAX_LIST_ROWS, MAX_MACHINE, MAX_MILESTONE_SIGNOFFS, MAX_NAME, MAX_PREVIEW_MODEL_BYTES,
    MAX_PROJECT_BYTES, MAX_REASON, MAX_RENDER_BYTES, MAX_TITLE,
};
use crate::publish::{EntryName, EntryRef, Page, PublisherSlug, Spdx, Text, Visibility};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

/// The `format` of a [`Bom`].
pub const BOM_FORMAT: u32 = 1;

/// A project of a publisher: `/{publisher}/{project}` in its routes and on
/// its share page.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProjectRef {
    pub publisher: PublisherSlug,
    pub project: EntryName,
}

/// `POST /v1/projects/{publisher}/{project}/revisions`: one saved file and
/// its previews. The project takes the visibility, licence and download
/// choice of its latest upload. The same bytes as the latest revision add
/// none and only change those settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectUpload {
    /// The revision this file was saved over; `None` for a project's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ContentHash>,
    /// The machine it comes from, as the owner's history shows it.
    pub machine: Text<MAX_MACHINE>,
    pub visibility: Visibility,
    /// Any licence, `LicenseRef-…` included (all rights reserved too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    /// Whether the share page offers the file for download.
    pub download: bool,
    /// The `.sparksmith` file, standard padded base64.
    pub file: String,
    pub previews: Previews,
    /// The project and revision this one was remixed from (1.6). A server
    /// takes it on the project's first upload, from an original that is
    /// public or the uploader's own, and keeps it: a later upload omits it
    /// or names the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remix_of: Option<RemixOf>,
    /// Structured hardware Engineering Change Order (ECO) metadata (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eco: Option<Box<RevisionEco>>,
    /// E2EE encryption header when this revision upload carries ciphertext (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<Box<E2eeEnvelope>>,
}

/// Immutable engineering quality scorecard attached to a hardware ECO revision (1.9).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineeringScorecard {
    #[serde(default)]
    pub erc_errors: u32,
    #[serde(default)]
    pub drc_errors: u32,
    #[serde(default)]
    pub drc_warnings: u32,
    #[serde(default)]
    pub open_nets: u32,
    #[serde(default)]
    pub via_count: u32,
    #[serde(default)]
    pub part_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_profile_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_mm: Option<[f64; 2]>,
}

impl EngineeringScorecard {
    /// Validate that optional board dimensions are finite and positive.
    pub fn check(&self) -> Result<()> {
        if let Some([w, h]) = self.board_mm
            && (!w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0)
        {
            return Err(Error::Invalid(
                "board_mm dimensions must be finite positive numbers".into(),
            ));
        }
        Ok(())
    }
}

/// Structured hardware Engineering Change Order (ECO) commit metadata (B2-1, 1.9).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RevisionEco {
    pub title: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_revisions: Vec<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scorecard: Option<EngineeringScorecard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset_blob: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_sig: Option<String>,
}

impl RevisionEco {
    /// Validate ECO text bounds, parent count, and optional scorecard.
    pub fn check(&self) -> Result<()> {
        if self.title.trim().is_empty() {
            return Err(Error::Invalid("ECO title must not be empty".into()));
        }
        if self.title.chars().count() > MAX_TITLE {
            return Err(Error::TooLarge(format!(
                "ECO title exceeds {MAX_TITLE} characters"
            )));
        }
        if self.rationale.chars().count() > MAX_REASON {
            return Err(Error::TooLarge(format!(
                "ECO rationale exceeds {MAX_REASON} characters"
            )));
        }
        if self.parent_revisions.len() > MAX_ECO_PARENTS {
            return Err(Error::TooLarge(format!(
                "ECO parent_revisions exceeds {MAX_ECO_PARENTS} entries"
            )));
        }
        if let Some(scorecard) = &self.scorecard {
            scorecard.check()?;
        }
        Ok(())
    }
}

/// Release lifecycle stage of a signed hardware milestone tag (B2-1, 1.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStage {
    Proto,
    Evt,
    Dvt,
    Pvt,
    Production,
}

impl MilestoneStage {
    pub const ALL: [Self; 5] = [
        Self::Proto,
        Self::Evt,
        Self::Dvt,
        Self::Pvt,
        Self::Production,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proto => "proto",
            Self::Evt => "evt",
            Self::Dvt => "dvt",
            Self::Pvt => "pvt",
            Self::Production => "production",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == word)
    }
}

/// Immutable, signed release milestone tag pinned to a project revision (B2-1, 1.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneTag {
    pub name: String,
    pub stage: MilestoneStage,
    pub revision: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_archive_sha256: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signoff_ids: Vec<String>,
    pub author_sig: String,
    #[serde(default)]
    pub created_at: u64,
}

impl MilestoneTag {
    /// Validate milestone name, signature presence, and signoff count bounds.
    pub fn check(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::Invalid("milestone name must not be empty".into()));
        }
        if self.name.chars().count() > MAX_NAME {
            return Err(Error::TooLarge(format!(
                "milestone name exceeds {MAX_NAME} characters"
            )));
        }
        if self.author_sig.trim().is_empty() {
            return Err(Error::Invalid(
                "milestone author_sig must not be empty".into(),
            ));
        }
        if self.signoff_ids.len() > MAX_MILESTONE_SIGNOFFS {
            return Err(Error::TooLarge(format!(
                "milestone signoff_ids exceeds {MAX_MILESTONE_SIGNOFFS} entries"
            )));
        }
        Ok(())
    }
}

/// `GET /v1/projects/{publisher}/{project}/milestones` reply (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneList {
    #[serde(default)]
    pub milestones: Vec<MilestoneTag>,
}

impl MilestoneList {
    pub fn check(&self) -> Result<()> {
        rows(self.milestones.len())?;
        for tag in &self.milestones {
            tag.check()?;
        }
        Ok(())
    }
}

/// What a remix was made from: another project and the revision of it
/// (1.6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemixOf {
    pub project: ProjectRef,
    pub revision: ContentHash,
}

/// The remixes of a project as its share page lists them (1.6).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remixes {
    /// Its shared remixes, public and link.
    pub total: usize,
    /// The public ones, newest first, at most [`MAX_LIST_ROWS`]; a link
    /// remix is counted, never named.
    pub public: Vec<ProjectRef>,
}

impl Remixes {
    pub fn check(&self) -> Result<()> {
        rows(self.public.len())
    }
}

/// What the app makes of a revision when it syncs. The server checks them
/// and re-encodes the renders before it serves them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previews {
    /// The board as binary glTF from the board plan's mesher, base64.
    pub model: String,
    /// Top and bottom renders, PNG, base64.
    pub top: String,
    pub bottom: String,
    pub bom: Bom,
}

/// The decoded bytes of an upload, each within its bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadBytes {
    pub file: Vec<u8>,
    pub model: Vec<u8>,
    pub top: Vec<u8>,
    pub bottom: Vec<u8>,
}

impl ProjectUpload {
    /// Decode the file and previews, refusing text that is not canonical
    /// base64 and anything over its bound; check the BOM. A plan's own
    /// smaller bound is the server's to apply.
    pub fn decode(&self) -> Result<UploadBytes> {
        let bytes = |text: &str, max: usize, what: &str| {
            if text.len() > max.div_ceil(3) * 4 {
                return Err(Error::TooLarge(format!("{what} exceeds {max} bytes")));
            }
            let data = base64_decode(text)
                .ok_or_else(|| Error::Invalid(format!("{what} is not standard base64")))?;
            if data.len() > max {
                return Err(Error::TooLarge(format!("{what} exceeds {max} bytes")));
            }
            Ok(data)
        };
        self.previews.bom.check()?;
        if let Some(eco) = &self.eco {
            eco.check()?;
        }
        if let Some(e2ee) = &self.e2ee {
            e2ee.check()?;
        }
        Ok(UploadBytes {
            file: bytes(&self.file, MAX_PROJECT_BYTES, "the project file")?,
            model: bytes(&self.previews.model, MAX_PREVIEW_MODEL_BYTES, "the model")?,
            top: bytes(&self.previews.top, MAX_RENDER_BYTES, "the top render")?,
            bottom: bytes(&self.previews.bottom, MAX_RENDER_BYTES, "the bottom render")?,
        })
    }
}

/// One revision of a project, as anyone who may see the project may see
/// it. It has no machine name: that is the owner's alone
/// ([`OwnerRevision`]), so no public reply can carry one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevisionInfo {
    /// SHA-256 of the file's bytes.
    pub sha256: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ContentHash>,
    pub bytes: u64,
    /// Seconds since the Unix epoch.
    pub uploaded_at: u64,
    /// Optional structured hardware ECO metadata for this revision (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eco: Option<Box<RevisionEco>>,
    /// Optional E2EE envelope header when this revision is encrypted (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<Box<E2eeEnvelope>>,
}

/// A revision as its owner sees it: the reply to an upload and a row of
/// [`RevisionList`]. Only the owner's routes send it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnerRevision {
    pub revision: RevisionInfo,
    /// The machine it came from; often a person's name.
    pub machine: Text<MAX_MACHINE>,
}

/// `GET /v1/projects/{publisher}/{project}/revisions` (the owner's): one
/// page, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevisionList {
    pub total: usize,
    pub revisions: Vec<OwnerRevision>,
}

/// One of the account's projects (the owner's).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectRow {
    pub project: ProjectRef,
    pub visibility: Visibility,
    pub latest: OwnerRevision,
    /// Revisions in its history.
    pub revisions: usize,
    /// Optional project E2EE policy summary (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<ProjectE2eePolicy>,
}

/// `GET /v1/account/projects`: one page, the latest change first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectList {
    pub total: usize,
    pub rows: Vec<ProjectRow>,
}

impl RevisionList {
    pub fn check(&self) -> Result<()> {
        rows(self.revisions.len())
    }
}

impl ProjectList {
    pub fn check(&self) -> Result<()> {
        rows(self.rows.len())
    }
}

/// How `GET /v1/projects` orders public showcase projects (1.7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSort {
    /// Most recently updated first (`updated`).
    #[default]
    Updated,
    /// Most remixed first (`remixes`).
    Remixes,
}

impl ProjectSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::Remixes => "remixes",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "updated" => Some(Self::Updated),
            "remixes" => Some(Self::Remixes),
            _ => None,
        }
    }
}

/// Query parameters for `GET /v1/projects` (1.7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublicProjectsQuery {
    pub page: Page,
    pub sort: ProjectSort,
}

/// One public project in the Hub showcase (`GET /v1/projects`, 1.7).
/// Clients derive its top render preview URL from [`ShareFile::Top`]
/// (`Route::ShareFile(project, ShareFile::Top)`) rather than carrying absolute
/// URLs on the wire.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicProjectRow {
    pub project: ProjectRef,
    pub title: Text<MAX_TITLE>,
    /// Latest public revision (contains no owner machine name).
    pub revision: RevisionInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    /// Whether [`ShareFile::Project`] is offered for download.
    #[serde(default)]
    pub download: bool,
    /// Number of shared remixes of this project.
    #[serde(default)]
    pub remix_count: u64,
    /// Seconds since the Unix epoch when the project was last updated.
    pub updated_at: u64,
    /// Original project if this is a remix of a public project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remix_of: Option<RemixOf>,
}

impl PublicProjectRow {
    /// Route for this project's `top.png` preview image.
    pub fn top_preview_route(&self) -> crate::route::Route {
        crate::route::Route::ShareFile(self.project.clone(), ShareFile::Top)
    }
}

/// `GET /v1/projects`: one page of public showcase projects (1.7).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PublicProjectsReply {
    pub total: usize,
    pub rows: Vec<PublicProjectRow>,
}

impl PublicProjectsReply {
    pub fn check(&self) -> Result<()> {
        rows(self.rows.len())
    }
}

fn rows(n: usize) -> Result<()> {
    if n > MAX_LIST_ROWS {
        return Err(Error::TooLarge(format!(
            "a list holds at most {MAX_LIST_ROWS} rows"
        )));
    }
    Ok(())
}

/// A project's bill of materials as its share page shows it: what the app's
/// `project.bom` reports under the active variant, in words, with the
/// registry entry each line's Part came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bom {
    /// [`BOM_FORMAT`].
    pub format: u32,
    pub lines: Vec<BomLine>,
}

/// Instances that buy the same thing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BomLine {
    /// In designator order.
    pub designators: Vec<Text<MAX_DESIGNATOR>>,
    pub quantity: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<Text<MAX_LABEL>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpn: Option<Text<MAX_LABEL>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<BomValue>,
    /// The registry entry the line's Part was imported from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<EntryRef>,
    /// Not fitted (do not populate) lines are listed, not bought.
    pub fitted: bool,
}

/// One value printed on a line (`Resistance` `10 kΩ`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BomValue {
    pub label: Text<MAX_LABEL>,
    pub text: Text<MAX_LABEL>,
}

impl Bom {
    /// Refuse another format and anything over a bound.
    pub fn check(&self) -> Result<()> {
        if self.format != BOM_FORMAT {
            return Err(Error::Invalid(format!(
                "BOM format {} is not supported ({BOM_FORMAT} is)",
                self.format
            )));
        }
        if self.lines.len() > MAX_BOM_LINES {
            return Err(Error::TooLarge(format!(
                "a BOM has at most {MAX_BOM_LINES} lines"
            )));
        }
        let designators: usize = self.lines.iter().map(|l| l.designators.len()).sum();
        if designators > MAX_BOM_DESIGNATORS {
            return Err(Error::TooLarge(format!(
                "a BOM has at most {MAX_BOM_DESIGNATORS} designators"
            )));
        }
        if self.lines.iter().any(|l| l.values.len() > MAX_BOM_VALUES) {
            return Err(Error::TooLarge(format!(
                "a BOM line prints at most {MAX_BOM_VALUES} values"
            )));
        }
        Ok(())
    }
}

/// `GET /v1/share/{publisher}/{project}`: what the read-only page of a
/// public or link project shows. Its files are [`ShareFile`]s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharePage {
    pub project: ProjectRef,
    pub title: Text<MAX_TITLE>,
    /// The revision shown.
    pub revision: RevisionInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    /// Whether [`ShareFile::Project`] is offered.
    pub download: bool,
    pub bom: Bom,
    /// The original, while it is public (1.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remix_of: Option<RemixOf>,
    /// Its remixes (1.6).
    #[serde(default)]
    pub remixes: Remixes,
    /// Optional E2EE policy metadata for opt-in `#fragment` browser decryption (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<ProjectE2eePolicy>,
}

/// A file of a share page, of its shown revision; served as itself, not as
/// JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShareFile {
    /// `model.glb`
    Model,
    /// `top.png`
    Top,
    /// `bottom.png`
    Bottom,
    /// `project.sparksmith`, when the owner offers it.
    Project,
}

impl ShareFile {
    pub const ALL: [Self; 4] = [Self::Model, Self::Top, Self::Bottom, Self::Project];

    /// Its last path segment.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Model => "model.glb",
            Self::Top => "top.png",
            Self::Bottom => "bottom.png",
            Self::Project => "project.sparksmith",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.file_name() == name)
    }

    /// Its `content-type`.
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Model => "model/gltf-binary",
            Self::Top | Self::Bottom => "image/png",
            Self::Project => "application/octet-stream",
        }
    }

    /// Bytes of it.
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Model => MAX_PREVIEW_MODEL_BYTES,
            Self::Top | Self::Bottom => MAX_RENDER_BYTES,
            Self::Project => MAX_PROJECT_BYTES,
        }
    }
}
