//! Holistic hardware projects online (contract 1.12): a single `Project`
//! container owning boards (PCBs), 3D assemblies, mechanical assets, revisions,
//! ECO metadata, signed milestones, rolled-up BOM, and share pages.
//!
//! A revision is named by the SHA-256 of the file's bytes and names its
//! parent; the server refuses one whose parent is not the board's latest
//! ([`crate::status::codes::PROJECT_DIVERGED`]), so nothing is overwritten.
use crate::ai::AiPrivacyMode;
use crate::assembly::{AssemblySummary, BoardSubstrateKind};
use crate::e2ee::{E2eeEnvelope, E2eeProjectInit, E2eeRevisionEnvelopes, ProjectE2eePolicy};
use crate::fab_order::{FabCompatibilityEntry, PublicFabOrderLink, check_fab_compatibility_list};
use crate::hash::{base64_decode, bytes_hash};
use crate::ids::{BoardSlug, ContentHash};
use crate::limits::{
    MAX_BOARD_ROLE, MAX_BOARDS_PER_PROJECT, MAX_BOM_BYTES, MAX_BOM_DESIGNATORS, MAX_BOM_LINES,
    MAX_BOM_VALUES, MAX_DESIGNATOR, MAX_ECO_PARENTS, MAX_FAB_ZIP_BYTES, MAX_LABEL, MAX_LIST_ROWS,
    MAX_MACHINE, MAX_MILESTONE_SIGNOFFS, MAX_NAME, MAX_PREVIEW_MODEL_BYTES, MAX_PROJECT_BYTES,
    MAX_REASON, MAX_RENDER_BYTES, MAX_SUMMARY, MAX_TITLE,
};
use crate::org::{MemberRow, OrgSlug};
use crate::publish::{EntryName, EntryRef, Page, PublisherSlug, Spdx, Text, Visibility};
use crate::review::{ResearchDocSummary, WorkspaceReviewCounts, WorkspaceRole};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

/// The `format` of a [`Bom`].
pub const BOM_FORMAT: u32 = 1;

/// Characters of a BOM line's structured purchasing identity key.
pub const MAX_BOM_PURCHASING_KEY: usize = 256;

/// A project of a publisher: `/{publisher}/{project}` in its routes and on
/// its share page.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProjectRef {
    pub publisher: PublisherSlug,
    pub project: EntryName,
}

fn default_qty_one() -> u32 {
    1
}

/// Summary of one PCB board contained inside a holistic [`ProjectDetail`] (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSummary {
    pub board: BoardSlug,
    pub title: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub substrate: BoardSubstrateKind,
    #[serde(default = "default_qty_one")]
    pub quantity_per_unit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_sha256: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_uploaded_at: Option<u64>,
    #[serde(default)]
    pub revisions: u64,
    #[serde(default)]
    pub open_notes: u64,
    #[serde(default)]
    pub approved_reviews: u64,
    /// Review counts scoped strictly to `(board, latest_sha256)`, distinct from
    /// all-time `approved_reviews` (contract 1.15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_reviews: Option<crate::review::WorkspaceReviewCounts>,
}

/// `GET /v1/projects/{pub}/{proj}/boards` reply (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardListReply {
    #[serde(default)]
    pub boards: Vec<BoardSummary>,
}

impl BoardListReply {
    pub fn check(&self) -> Result<()> {
        if self.boards.len() > MAX_BOARDS_PER_PROJECT {
            return Err(Error::TooLarge(format!(
                "a project holds at most {MAX_BOARDS_PER_PROJECT} boards"
            )));
        }
        Ok(())
    }
}

/// `PUT /v1/projects/{pub}/{proj}/boards/{board}` request (1.12; optional
/// `role` / `quantity_per_unit` in 1.15 so sync upserts preserve existing Hub
/// board metadata when omitted).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertBoardRequest {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub substrate: BoardSubstrateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity_per_unit: Option<u32>,
}

impl UpsertBoardRequest {
    pub fn check(&self) -> Result<()> {
        if self.title.trim().is_empty() {
            return Err(Error::Invalid("board title must not be empty".into()));
        }
        if self.title.chars().count() > MAX_TITLE {
            return Err(Error::TooLarge(format!(
                "board title exceeds {MAX_TITLE} characters"
            )));
        }
        if let Some(role) = &self.role
            && role.chars().count() > MAX_BOARD_ROLE
        {
            return Err(Error::TooLarge(format!(
                "board role exceeds {MAX_BOARD_ROLE} characters"
            )));
        }
        if matches!(self.quantity_per_unit, Some(0)) {
            return Err(Error::Invalid(
                "board quantity_per_unit must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

/// `PUT /v1/projects/{pub}/{proj}/boards/{board}` reply (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardReply {
    pub board: BoardSummary,
}

/// Compact summary of a holistic project returned in org listings (`OrgDetailReply.projects`) (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project: ProjectRef,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<OrgSlug>,
    #[serde(default)]
    pub board_count: u64,
    #[serde(default)]
    pub doc_count: u64,
    #[serde(default)]
    pub member_count: u64,
    #[serde(default)]
    pub open_notes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_assembly: Option<AssemblySummary>,
    #[serde(default)]
    pub updated_at: u64,
}

/// `POST /v1/projects` request: create a holistic hardware project (1.12,
/// extended in 1.14 with atomic `e2ee_init`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectRequest {
    pub publisher: PublisherSlug,
    pub project: EntryName,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<OrgSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    /// Optional atomic Zero-Knowledge E2EE initialization (policy + initial
    /// wrapped DEKs) provisioned in the same transaction as project creation
    /// (1.14). Requires `visibility != Visibility::Public`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee_init: Option<E2eeProjectInit>,
}

impl CreateProjectRequest {
    pub fn check(&self) -> Result<()> {
        if self.title.trim().is_empty() {
            return Err(Error::Invalid("project title must not be empty".into()));
        }
        if self.title.chars().count() > MAX_TITLE {
            return Err(Error::TooLarge(format!(
                "project title exceeds {MAX_TITLE} characters"
            )));
        }
        if self.description.chars().count() > MAX_SUMMARY {
            return Err(Error::TooLarge(format!(
                "project description exceeds {MAX_SUMMARY} characters"
            )));
        }
        if let Some(e2ee_init) = &self.e2ee_init {
            if self.visibility == Visibility::Public {
                return Err(Error::Invalid(
                    "public projects cannot enable Zero-Knowledge E2EE".into(),
                ));
            }
            e2ee_init.check()?;
        }
        Ok(())
    }
}

/// `PATCH /v1/projects/{pub}/{proj}` request: explicitly update project
/// metadata and sharing settings (`visibility`, `licence`, `download`)
/// separately from revision uploads (1.12, `download` added in 1.14).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProjectRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<OrgSlug>,
}

impl UpdateProjectRequest {
    pub fn check(&self) -> Result<()> {
        if let Some(title) = &self.title {
            if title.trim().is_empty() {
                return Err(Error::Invalid("project title must not be empty".into()));
            }
            if title.chars().count() > MAX_TITLE {
                return Err(Error::TooLarge(format!(
                    "project title exceeds {MAX_TITLE} characters"
                )));
            }
        }
        if let Some(description) = &self.description
            && description.chars().count() > MAX_SUMMARY
        {
            return Err(Error::TooLarge(format!(
                "project description exceeds {MAX_SUMMARY} characters"
            )));
        }
        Ok(())
    }
}

/// `GET /v1/projects/{pub}/{proj}` reply: full holistic project detail (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDetail {
    pub project: ProjectRef,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<OrgSlug>,
    pub role: WorkspaceRole,
    #[serde(default)]
    pub boards: Vec<BoardSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_assembly: Option<AssemblySummary>,
    #[serde(default)]
    pub members: Vec<MemberRow>,
    #[serde(default)]
    pub docs: Vec<ResearchDocSummary>,
    #[serde(default)]
    pub e2ee_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_mode: Option<AiPrivacyMode>,
    #[serde(default)]
    pub open_notes: u64,
    #[serde(default)]
    pub review_counts: WorkspaceReviewCounts,
    #[serde(default)]
    pub updated_at: u64,
}

/// `GET /v1/projects/{pub}/{proj}/members` reply (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMembersReply {
    #[serde(default)]
    pub members: Vec<MemberRow>,
}

/// Query parameters for `GET /v1/projects/{pub}/{proj}/boards/{board}/diff?from=&to=` (1.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoardDiffQuery {
    pub from: ContentHash,
    pub to: ContentHash,
}

/// Format query parameter for `GET /v1/projects/{pub}/{proj}/bom` (1.12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BomFormat {
    #[default]
    Json,
    Csv,
}

impl BomFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "json" => Some(Self::Json),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }
}

/// Query parameters for `GET /v1/projects/{pub}/{proj}/bom?format=json|csv&assembly_rev=` (1.12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProjectBomQuery {
    pub format: BomFormat,
    pub assembly_rev: Option<u64>,
}

/// Per-board usage breakdown for one [`RolledUpBomLine`] (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBomBoard {
    /// Board slug inside this project (e.g. `"main"`, `"esc"`).
    pub board: BoardSlug,
    #[serde(default)]
    pub board_role: String,
    #[serde(default)]
    pub quantity_per_unit: u32,
    #[serde(default)]
    pub board_quantity: u32,
    #[serde(default)]
    pub designators: Vec<String>,
}

/// One aggregated component line across all boards and assets in a project (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBomLine {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    #[serde(default)]
    pub summary: String,
    pub fitted: bool,
    pub total_quantity: u32,
    #[serde(default)]
    pub boards: Vec<RolledUpBomBoard>,
}

/// `GET /v1/projects/{pub}/{proj}/bom` JSON reply (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBom {
    /// `"publisher/project"` identifier of the project.
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_rev: Option<u64>,
    #[serde(default)]
    pub boards_included: u64,
    #[serde(default)]
    pub unique_lines: u64,
    #[serde(default)]
    pub total_fitted_parts: u64,
    #[serde(default)]
    pub lines: Vec<RolledUpBomLine>,
}

/// `POST /v1/projects/{publisher}/{project}/boards/{board}/revisions`: one saved file and
/// its previews.
///
/// Since contract 1.14, `visibility`, `licence`, and `download` are optional:
/// ordinary revision pushes omit them so Hub preserves the project's current
/// authoritative settings (defaulting to [`Visibility::Private`], no licence,
/// and `download: false` only when implicitly creating a brand-new project).
/// Deliberate visibility/licence/download changes use
/// `PATCH /v1/projects/{publisher}/{project}` ([`UpdateProjectRequest`]) or
/// `POST /v1/projects/{publisher}/{project}/visibility`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectUpload {
    /// The revision this file was saved over; `None` for a project's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ContentHash>,
    /// The machine it comes from, as the owner's history shows it.
    pub machine: Text<MAX_MACHINE>,
    /// Optional visibility override (`None` preserves the server's current
    /// visibility; defaults to [`Visibility::Private`] when creating a new
    /// project, 1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    /// Any licence, `LicenseRef-…` included (all rights reserved too).
    /// `None` preserves the server's current licence on existing projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    /// Whether the share page offers the file for download (`None` preserves
    /// the server's current download setting; defaults to `false` when
    /// creating a new project, 1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<bool>,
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
    /// Canonical per-asset E2EE envelopes (`project`, `top`, `bottom`, `model`,
    /// `bom`) required whenever this revision upload carries ciphertext (1.15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee_assets: Option<Box<E2eeRevisionEnvelopes>>,
    /// Optional AES-256-GCM encrypted BOM JSON ciphertext, standard padded
    /// base64, bounded to [`MAX_BOM_BYTES`] (1.14). Paired with
    /// `e2ee_assets.bom` so unlocked browsers and local clients can compare
    /// BOMs while `previews.bom` stays redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_bom_b64: Option<String>,
    /// Optional verified public fabrication ZIP (`fab.zip`), standard padded
    /// base64, bounded to [`MAX_FAB_ZIP_BYTES`] (1.13). Allowed on public,
    /// non-E2EE revisions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_zip: Option<String>,
    /// Optional SHA-256 of the verified public fabrication ZIP (1.13). Allowed
    /// on public, non-E2EE revisions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_fab_zip_sha256: Option<ContentHash>,
    /// Rich per-fab compatibility evaluation for public, non-E2EE revisions
    /// (contract 1.16; cleanly replaces `compatible_fab_providers`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fab_compatibility: Vec<FabCompatibilityEntry>,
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

/// `GET /v1/projects/{publisher}/{project}/boards/{board}/milestones` reply (1.12).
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
    pub fab_zip: Option<Vec<u8>>,
    pub encrypted_bom: Option<Vec<u8>>,
}

fn decode_base64_bounded(text: &str, max: usize, what: &str) -> Result<Vec<u8>> {
    if text.len() > max.div_ceil(3) * 4 {
        return Err(Error::TooLarge(format!("{what} exceeds {max} bytes")));
    }
    let data = base64_decode(text)
        .ok_or_else(|| Error::Invalid(format!("{what} is not standard base64")))?;
    if data.len() > max {
        return Err(Error::TooLarge(format!("{what} exceeds {max} bytes")));
    }
    Ok(data)
}

impl ProjectUpload {
    /// Whether this revision upload carries end-to-end encrypted payloads.
    pub fn is_e2ee(&self) -> bool {
        self.e2ee_assets.is_some()
    }

    /// Canonical project-file E2EE envelope from `e2ee_assets`, if encrypted.
    pub fn project_e2ee(&self) -> Option<&E2eeEnvelope> {
        self.e2ee_assets.as_deref().map(|assets| &assets.project)
    }

    fn check_metadata(&self) -> Result<()> {
        self.previews.bom.check()?;
        if let Some(eco) = &self.eco {
            eco.check()?;
        }
        if let Some(assets) = &self.e2ee_assets {
            assets.check()?;
        }
        if self.encrypted_bom_b64.is_some()
            && self
                .e2ee_assets
                .as_ref()
                .and_then(|assets| assets.bom.as_ref())
                .is_none()
        {
            return Err(Error::Invalid(
                "encrypted_bom_b64 requires e2ee_assets.bom envelope".into(),
            ));
        }
        if self.fab_zip.is_some() || self.public_fab_zip_sha256.is_some() {
            if self.is_e2ee() {
                return Err(Error::Invalid(
                    "public fabrication ZIP is forbidden on E2EE revisions".into(),
                ));
            }
            if matches!(self.visibility, Some(vis) if vis != Visibility::Public) {
                return Err(Error::Invalid(
                    "public fabrication ZIP is only allowed on public revisions".into(),
                ));
            }
        }
        if !self.fab_compatibility.is_empty() {
            if self.is_e2ee() {
                return Err(Error::Invalid(
                    "fab_compatibility is forbidden on E2EE revisions".into(),
                ));
            }
            if matches!(self.visibility, Some(vis) if vis != Visibility::Public) {
                return Err(Error::Invalid(
                    "fab_compatibility is only allowed on public revisions".into(),
                ));
            }
            check_fab_compatibility_list(&self.fab_compatibility)?;
        }
        Ok(())
    }

    fn decode_fab_zip(&self) -> Result<Option<Vec<u8>>> {
        let Some(fab_zip) = &self.fab_zip else {
            return Ok(None);
        };
        let data = decode_base64_bounded(fab_zip, MAX_FAB_ZIP_BYTES, "the public fabrication ZIP")?;
        if let Some(expected) = self.public_fab_zip_sha256
            && bytes_hash(&data) != expected
        {
            return Err(Error::Invalid(
                "public_fab_zip_sha256 does not match fab_zip bytes".into(),
            ));
        }
        Ok(Some(data))
    }

    fn decode_encrypted_bom(&self) -> Result<Option<Vec<u8>>> {
        let Some(bom_b64) = &self.encrypted_bom_b64 else {
            return Ok(None);
        };
        let max_bom = usize::try_from(MAX_BOM_BYTES).unwrap_or(usize::MAX);
        let data = decode_base64_bounded(bom_b64, max_bom, "the encrypted BOM")?;
        Ok(Some(data))
    }

    /// Validate BOM, optional ECO/E2EE headers, per-asset E2EE envelopes,
    /// optional `encrypted_bom_b64`, public-only fab ZIP privacy boundary, and
    /// optional `fab_zip` encoding/hash/size bounds.
    pub fn check(&self) -> Result<()> {
        self.check_metadata()?;
        let _ = self.decode_fab_zip()?;
        let _ = self.decode_encrypted_bom()?;
        Ok(())
    }

    /// Decode the file, previews, optional public fabrication ZIP, and
    /// optional encrypted BOM, refusing text that is not canonical base64 and
    /// anything over its bound; check the BOM, ECO, E2EE, and public-only fab
    /// ZIP invariants. A plan's own smaller bound is the server's to apply.
    pub fn decode(&self) -> Result<UploadBytes> {
        self.check_metadata()?;
        let fab_zip = self.decode_fab_zip()?;
        let encrypted_bom = self.decode_encrypted_bom()?;
        Ok(UploadBytes {
            file: decode_base64_bounded(&self.file, MAX_PROJECT_BYTES, "the project file")?,
            model: decode_base64_bounded(
                &self.previews.model,
                MAX_PREVIEW_MODEL_BYTES,
                "the model",
            )?,
            top: decode_base64_bounded(&self.previews.top, MAX_RENDER_BYTES, "the top render")?,
            bottom: decode_base64_bounded(
                &self.previews.bottom,
                MAX_RENDER_BYTES,
                "the bottom render",
            )?,
            fab_zip,
            encrypted_bom,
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
    /// Canonical per-asset E2EE envelopes (`project`, `top`, `bottom`, `model`,
    /// `bom`) for independently encrypted revision assets (1.15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee_assets: Option<Box<E2eeRevisionEnvelopes>>,
    /// Optional SHA-256 of the verified public fabrication ZIP (1.13, public
    /// non-E2EE revisions only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_fab_zip_sha256: Option<ContentHash>,
    /// Rich per-fab compatibility evaluation (contract 1.16, public non-E2EE
    /// revisions only; single source of truth read via `SharePage::revision`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fab_compatibility: Vec<FabCompatibilityEntry>,
}

impl RevisionInfo {
    /// Whether this revision carries end-to-end encrypted payloads.
    pub fn is_e2ee(&self) -> bool {
        self.e2ee_assets.is_some()
    }

    /// Canonical project-file E2EE envelope from `e2ee_assets`, if encrypted.
    pub fn project_e2ee(&self) -> Option<&E2eeEnvelope> {
        self.e2ee_assets.as_deref().map(|assets| &assets.project)
    }

    /// Validate optional ECO/E2EE metadata and enforce that
    /// `public_fab_zip_sha256` and `fab_compatibility` are never attached to an
    /// E2EE revision.
    pub fn check(&self) -> Result<()> {
        if let Some(eco) = &self.eco {
            eco.check()?;
        }
        if let Some(assets) = &self.e2ee_assets {
            assets.check()?;
        }
        if self.e2ee_assets.is_some() && self.public_fab_zip_sha256.is_some() {
            return Err(Error::Invalid(
                "public_fab_zip_sha256 is forbidden on E2EE revisions".into(),
            ));
        }
        if !self.fab_compatibility.is_empty() {
            if self.e2ee_assets.is_some() {
                return Err(Error::Invalid(
                    "fab_compatibility is forbidden on E2EE revisions".into(),
                ));
            }
            check_fab_compatibility_list(&self.fab_compatibility)?;
        }
        Ok(())
    }
}

/// A revision as its owner sees it: the reply to an upload and a row of
/// [`RevisionList`]. Only the owner's routes send it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnerRevision {
    pub revision: RevisionInfo,
    /// The machine it came from; often a person's name.
    pub machine: Text<MAX_MACHINE>,
}

/// `GET /v1/projects/{publisher}/{project}/boards/{board}/revisions` (the owner's): one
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
    /// Optional owning organization slug (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<OrgSlug>,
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

/// How `GET /v1/projects` orders public showcase projects (1.7, extended 1.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSort {
    /// Most recently updated first (`updated`).
    #[default]
    Updated,
    /// Most remixed first (`remixes`).
    Remixes,
    /// Curated featured examples first (`featured`: `featured_rank ASC, updated_at DESC`, 1.14).
    Featured,
}

impl ProjectSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::Remixes => "remixes",
            Self::Featured => "featured",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "updated" => Some(Self::Updated),
            "remixes" => Some(Self::Remixes),
            "featured" => Some(Self::Featured),
            _ => None,
        }
    }
}

/// Query parameters for `GET /v1/projects` (1.7, extended 1.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublicProjectsQuery {
    pub page: Page,
    pub sort: ProjectSort,
    /// Restrict results to curated featured example projects (`?featured=true`, 1.14).
    pub featured: bool,
}

impl PublicProjectsQuery {
    /// Convenience query for Desktop Home & Open Example: featured public
    /// examples in curated rank order (`?featured=true&sort=featured`).
    pub fn featured_examples(limit: u64) -> Self {
        Self {
            page: Page { limit, offset: 0 },
            sort: ProjectSort::Featured,
            featured: true,
        }
    }
}

/// One public project in the Hub showcase (`GET /v1/projects`, 1.7, extended 1.14).
/// Clients derive its top render preview URL from [`ShareFile::Top`]
/// (`Route::ShareFile(project, ShareFile::Top)`) and 1-click download URL from
/// [`ShareFile::Project`] (`Route::ShareFile(project, ShareFile::Project)`)
/// rather than carrying absolute URLs on the wire.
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
    /// Whether this public project is curated as a featured example (1.14).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub featured: bool,
    /// Optional curated ordering rank for featured examples (`featured_rank ASC`, 1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured_order: Option<u32>,
    /// Short human-readable summary for showcase / example cards (1.14).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Optional copper layer count badge (1..=64, 1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<u8>,
    /// Optional placed part count badge (1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_count: Option<u32>,
}

impl PublicProjectRow {
    /// Route for this project's `top.png` preview image.
    pub fn top_preview_route(&self) -> crate::route::Route {
        crate::route::Route::ShareFile(self.project.clone(), ShareFile::Top)
    }

    /// Route for anonymous 1-click `.sparksmith` download (`ShareFile::Project`).
    pub fn project_download_route(&self) -> crate::route::Route {
        crate::route::Route::ShareFile(self.project.clone(), ShareFile::Project)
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
        rows(self.rows.len())?;
        for row in &self.rows {
            if row.description.chars().count() > crate::limits::MAX_SUMMARY {
                return Err(Error::TooLarge(format!(
                    "public project description exceeds {} characters",
                    crate::limits::MAX_SUMMARY
                )));
            }
            if row.description.chars().any(char::is_control) {
                return Err(Error::Invalid(
                    "public project description must not contain control characters".into(),
                ));
            }
            if let Some(layers) = row.layers
                && !(1..=64).contains(&layers)
            {
                return Err(Error::Invalid(format!(
                    "public project layers {layers} must be 1..=64"
                )));
            }
        }
        Ok(())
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
    /// Stable structured purchasing identity key emitted by the core/desktop
    /// BOM builder so Hub rollup never collapses distinct footprints,
    /// components, or requirements by display text alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchasing_key: Option<String>,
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
        let designators: usize = self
            .lines
            .iter()
            .try_fold(0usize, |acc, l| acc.checked_add(l.designators.len()))
            .ok_or_else(|| {
                Error::TooLarge(format!(
                    "a BOM has at most {MAX_BOM_DESIGNATORS} designators"
                ))
            })?;
        if designators > MAX_BOM_DESIGNATORS {
            return Err(Error::TooLarge(format!(
                "a BOM has at most {MAX_BOM_DESIGNATORS} designators"
            )));
        }
        for line in &self.lines {
            if line.values.len() > MAX_BOM_VALUES {
                return Err(Error::TooLarge(format!(
                    "a BOM line prints at most {MAX_BOM_VALUES} values"
                )));
            }
            if let Some(key) = &line.purchasing_key {
                if key.trim().is_empty() {
                    return Err(Error::Invalid(
                        "a BOM line purchasing_key must not be empty".into(),
                    ));
                }
                if key.chars().count() > MAX_BOM_PURCHASING_KEY {
                    return Err(Error::TooLarge(format!(
                        "a BOM line purchasing_key exceeds {MAX_BOM_PURCHASING_KEY} characters"
                    )));
                }
                if key.chars().any(char::is_control) {
                    return Err(Error::Invalid(
                        "a BOM line purchasing_key must not contain control characters".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `GET /v1/share/{publisher}/{project}`: what the read-only page of a
/// public or link project shows. Its files are [`ShareFile`]s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharePage {
    pub project: ProjectRef,
    /// Board slug shown on the share page (defaults to `"main"` when omitted
    /// by older senders, always serialized on the wire).
    #[serde(default = "BoardSlug::main")]
    pub board: BoardSlug,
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
    /// Byte size of the verified public `fab.zip` when offered (1.13, public
    /// non-E2EE boards only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_zip_bytes: Option<u64>,
    /// Optional pre-built 1-click public fab order links (1.13, public
    /// non-E2EE boards only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fab_order_links: Vec<PublicFabOrderLink>,
}

impl SharePage {
    /// Validate share page invariants, including refusal of public fab ZIP
    /// metadata, `revision.fab_compatibility`, or order links on E2EE share
    /// pages.
    pub fn check(&self) -> Result<()> {
        self.revision.check()?;
        self.bom.check()?;
        self.remixes.check()?;
        if (self.e2ee.is_some() || self.revision.e2ee_assets.is_some())
            && (self.fab_zip_bytes.is_some()
                || !self.fab_order_links.is_empty()
                || !self.revision.fab_compatibility.is_empty())
        {
            return Err(Error::Invalid(
                "public fab ordering artifacts are forbidden on E2EE share pages".into(),
            ));
        }
        if let Some(bytes) = self.fab_zip_bytes
            && bytes > MAX_FAB_ZIP_BYTES as u64
        {
            return Err(Error::TooLarge(format!(
                "fab_zip_bytes exceeds {MAX_FAB_ZIP_BYTES} bytes"
            )));
        }
        for link in &self.fab_order_links {
            link.check().map_err(Error::Invalid)?;
        }
        Ok(())
    }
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
    /// `fab.zip`, verified public fabrication archive for public non-E2EE boards (1.13).
    FabZip,
}

impl ShareFile {
    pub const ALL: [Self; 5] = [
        Self::Model,
        Self::Top,
        Self::Bottom,
        Self::Project,
        Self::FabZip,
    ];

    /// Its last path segment.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Model => "model.glb",
            Self::Top => "top.png",
            Self::Bottom => "bottom.png",
            Self::Project => "project.sparksmith",
            Self::FabZip => "fab.zip",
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
            Self::FabZip => "application/zip",
        }
    }

    /// Bytes of it.
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Model => MAX_PREVIEW_MODEL_BYTES,
            Self::Top | Self::Bottom => MAX_RENDER_BYTES,
            Self::Project => MAX_PROJECT_BYTES,
            Self::FabZip => MAX_FAB_ZIP_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn sample_line(des: &str, key: Option<String>) -> std::result::Result<BomLine, String> {
        Ok(BomLine {
            designators: vec![Text::new(des).ok_or("designator")?],
            quantity: 1,
            manufacturer: None,
            mpn: None,
            values: Vec::new(),
            part: None,
            purchasing_key: key,
            fitted: true,
        })
    }

    #[test]
    fn bom_line_purchasing_key_is_optional_and_bounded() -> TestResult {
        // Backward compatibility: older JSON without `purchasing_key` decodes and omits it on re-encode.
        let legacy = r#"{"designators":["R1"],"quantity":1,"fitted":true}"#;
        let parsed: BomLine = serde_json::from_str(legacy)?;
        assert_eq!(parsed.purchasing_key, None);
        let reencoded = serde_json::to_string(&parsed)?;
        assert!(
            !reencoded.contains("purchasing_key"),
            "None purchasing_key must be omitted on serialization: {reencoded}"
        );

        // Exact max length passes.
        let exact = Bom {
            format: BOM_FORMAT,
            lines: vec![sample_line("R1", Some("k".repeat(MAX_BOM_PURCHASING_KEY)))?],
        };
        exact.check()?;

        // One over max length fails with TooLarge.
        let too_long = Bom {
            format: BOM_FORMAT,
            lines: vec![sample_line(
                "R1",
                Some("k".repeat(MAX_BOM_PURCHASING_KEY + 1)),
            )?],
        };
        assert!(matches!(too_long.check(), Err(Error::TooLarge(_))));

        // Empty or control-char keys fail with Invalid.
        let empty = Bom {
            format: BOM_FORMAT,
            lines: vec![sample_line("R1", Some("   ".into()))?],
        };
        assert!(matches!(empty.check(), Err(Error::Invalid(_))));

        let ctrl = Bom {
            format: BOM_FORMAT,
            lines: vec![sample_line("R1", Some("generic:\n0402".into()))?],
        };
        assert!(matches!(ctrl.check(), Err(Error::Invalid(_))));
        Ok(())
    }

    #[test]
    fn bom_check_enforces_line_designator_and_value_bounds() -> TestResult {
        let base_line = sample_line("R1", Some("generic:r1".into()))?;

        // Over MAX_BOM_LINES fails.
        let over_lines = Bom {
            format: BOM_FORMAT,
            lines: vec![base_line.clone(); MAX_BOM_LINES + 1],
        };
        assert!(matches!(over_lines.check(), Err(Error::TooLarge(_))));

        // Over MAX_BOM_VALUES fails.
        let val = BomValue {
            label: Text::new("L").ok_or("label")?,
            text: Text::new("V").ok_or("text")?,
        };
        let mut line_over_values = base_line.clone();
        line_over_values.values = vec![val; MAX_BOM_VALUES + 1];
        let over_values = Bom {
            format: BOM_FORMAT,
            lines: vec![line_over_values],
        };
        assert!(matches!(over_values.check(), Err(Error::TooLarge(_))));

        // Over MAX_BOM_DESIGNATORS fails.
        let des = Text::new("R1").ok_or("des")?;
        let line_100k = BomLine {
            designators: vec![des.clone(); MAX_BOM_DESIGNATORS],
            quantity: MAX_BOM_DESIGNATORS as u32,
            manufacturer: None,
            mpn: None,
            values: Vec::new(),
            part: None,
            purchasing_key: Some("generic:bulk".into()),
            fitted: true,
        };
        let at_des_limit = Bom {
            format: BOM_FORMAT,
            lines: vec![line_100k.clone()],
        };
        at_des_limit.check()?;

        let over_des = Bom {
            format: BOM_FORMAT,
            lines: vec![line_100k, base_line],
        };
        assert!(matches!(over_des.check(), Err(Error::TooLarge(_))));
        Ok(())
    }

    #[test]
    fn bom_parity_vector_matches_contract_bounds_and_distinct_keys() -> TestResult {
        #[derive(Deserialize)]
        struct Limits {
            max_bom_lines: usize,
            max_bom_designators: usize,
            max_bom_values: usize,
            max_designator: usize,
            max_label: usize,
            max_bom_purchasing_key: usize,
            max_bom_bytes: u64,
        }
        #[derive(Deserialize)]
        struct ParityFixture {
            format: u32,
            limits: Limits,
            bom: Bom,
        }

        let fixture: ParityFixture =
            serde_json::from_str(include_str!("../vectors/bom-parity.json"))?;
        assert_eq!(fixture.format, 1);
        assert_eq!(fixture.limits.max_bom_lines, MAX_BOM_LINES);
        assert_eq!(fixture.limits.max_bom_designators, MAX_BOM_DESIGNATORS);
        assert_eq!(fixture.limits.max_bom_values, MAX_BOM_VALUES);
        assert_eq!(fixture.limits.max_designator, MAX_DESIGNATOR);
        assert_eq!(fixture.limits.max_label, MAX_LABEL);
        assert_eq!(
            fixture.limits.max_bom_purchasing_key,
            MAX_BOM_PURCHASING_KEY
        );
        assert_eq!(fixture.limits.max_bom_bytes, MAX_BOM_BYTES);

        fixture.bom.check()?;
        assert_eq!(fixture.bom.lines.len(), 4);
        assert!(fixture.bom.lines[0].part.is_some());
        assert!(fixture.bom.lines[1].part.is_none());
        assert!(fixture.bom.lines[2].part.is_none());
        assert!(!fixture.bom.lines[3].fitted);

        let keys: BTreeSet<&str> = fixture
            .bom
            .lines
            .iter()
            .filter_map(|l| l.purchasing_key.as_deref())
            .collect();
        assert_eq!(
            keys.len(),
            fixture.bom.lines.len(),
            "every distinct parity line must carry a distinct purchasing_key"
        );
        Ok(())
    }
}
