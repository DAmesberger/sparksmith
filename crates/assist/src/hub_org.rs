//! Organizations, Holistic Projects, Cross-Company Collaborators, and
//! Rolled-Up Project BOM HTTP client (`sparksmith-hub-contract` 1.12).
//!
//! Offline-first & zero-account invariant:
//! - [`HubOrgClient::from_keychain_optional`] returns `None` silently when
//!   signed out or offline.
//! - `*_or_empty` / `*_or_offline` helpers silently return empty results so
//!   the Org & Project UI stays completely hidden when offline or unsigned-in.
use crate::hub_review::{HubError, HubTransport};
use crate::model::keys::Secret;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::ContentHash;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::review::WorkspaceRole;
use sparksmith_hub_contract::route::Route;

pub use sparksmith_hub_contract::assembly::{
    AssemblyBlobReceipt, AssemblyListReply, AssemblyPin, AssemblyRev, AssemblySnapshotReply,
    AssemblySummary, BoardSubstrateKind, CreateAssemblyRequest, MechanicalFormat, ic_node_key,
    mech_node_key, pcb_node_key,
};
pub use sparksmith_hub_contract::ids::BoardSlug;
pub use sparksmith_hub_contract::org::{
    CreateOrgRequest, InviteMemberRequest, MemberReply, MemberRow, OrgDetailReply, OrgPolicy,
    OrgReply, OrgSlug, OrgSummary, OrgsReply,
};
pub use sparksmith_hub_contract::project::{
    BoardListReply, BoardReply, BoardSummary, BomFormat, CreateProjectRequest, ProjectBomQuery,
    ProjectDetail, ProjectMembersReply, ProjectSummary, RolledUpBom, RolledUpBomBoard,
    RolledUpBomLine, UpdateProjectRequest, UpsertBoardRequest,
};
pub use sparksmith_hub_contract::publish::{Spdx, Visibility};

/// Error code emitted when multi-board 3D assembly uploads or 3D assembly notes
/// are refused because the target project or its organization enforces E2EE
/// (or because authoritative E2EE policy could not be verified).
pub const E2EE_ASSEMBLY_UNSUPPORTED_CODE: &str =
    sparksmith_hub_contract::status::codes::E2EE_ASSEMBLY_UNSUPPORTED;

/// Authoritative project + organization E2EE policy snapshot fetched from Hub
/// before generating or transmitting any assembly artifact (GLB, ERC, BOM,
/// net index, or 3D review notes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssemblyE2eePolicy {
    pub project_e2ee_enabled: bool,
    pub org_slug: Option<OrgSlug>,
    pub org_require_e2ee: bool,
    pub visibility: Visibility,
    pub licence: Option<Spdx>,
    pub existing_boards: Vec<BoardSummary>,
}

impl AssemblyE2eePolicy {
    /// True whenever either the project or its owning organization enforces
    /// Zero-Knowledge E2EE.
    pub fn e2ee_enforced(&self) -> bool {
        self.project_e2ee_enabled || self.org_require_e2ee
    }
}

/// Format a clear, actionable fail-closed error when Hub rejects an assembly
/// write due to E2EE enforcement (including mid-sync policy changes returning
/// `409`/`503` `e2ee.assembly_unsupported` or `e2ee.required`).
pub fn format_assembly_hub_error(context: &str, err: &HubError) -> String {
    if let HubError::Api {
        status,
        code: Some(code),
        message,
    } = err
        && (code == E2EE_ASSEMBLY_UNSUPPORTED_CODE
            || code == sparksmith_hub_contract::status::codes::E2EE_REQUIRED)
    {
        return format!(
            "Refused ({E2EE_ASSEMBLY_UNSUPPORTED_CODE}, HTTP {status}): multi-board 3D assembly uploads are blocked for end-to-end encrypted projects until encrypted assembly sync is supported ({message})."
        );
    }
    format!("{context}: {err}")
}

/// Synchronous HTTP client for `/v1/orgs/...` and holistic project container
/// routes on `hub.sparksmith.io`.
#[derive(Clone)]
pub struct HubOrgClient {
    transport: HubTransport,
}

impl HubOrgClient {
    /// Construct a client using the OS keychain bearer token for `registry_url`.
    pub fn from_keychain(registry_url: &str) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::from_keychain(registry_url)?,
        })
    }

    /// Offline-first constructor: returns `None` silently when signed out or
    /// unconfigured.
    pub fn from_keychain_optional(registry_url: &str) -> Option<Self> {
        HubTransport::from_keychain_optional(registry_url).map(|transport| Self { transport })
    }

    /// Construct a client with an explicit bearer token.
    pub fn new(registry_url: &str, token: Secret) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::new(registry_url, token)?,
        })
    }

    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    // --- Organizations ---

    /// `GET /v1/orgs`
    pub fn list_orgs(&self) -> Result<Vec<OrgSummary>, HubError> {
        let reply: OrgsReply = self.transport.json(&Route::Orgs, None)?;
        Ok(reply.orgs)
    }

    /// Offline-safe wrapper: silently returns empty when offline/signed out.
    pub fn list_orgs_or_empty(&self) -> Vec<OrgSummary> {
        self.list_orgs().unwrap_or_default()
    }

    /// `POST /v1/orgs` (requires Team plan)
    pub fn create_org(&self, slug: &str, name: &str) -> Result<OrgSummary, HubError> {
        let route = Route::CreateOrg;
        let body = serde_json::to_vec(&CreateOrgRequest {
            slug: slug.to_owned(),
            name: name.to_owned(),
        })
        .map_err(|e| HubError::Config(format!("cannot encode org request: {e}")))?;
        let reply: OrgReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.org)
    }

    /// `GET /v1/orgs/{org}`
    pub fn get_org(&self, org: &OrgSlug) -> Result<OrgDetailReply, HubError> {
        let route = Route::OrgDetail(org.clone());
        self.transport.json(&route, None)
    }

    /// `DELETE /v1/orgs/{org}`
    pub fn delete_org(&self, org: &OrgSlug) -> Result<(), HubError> {
        let route = Route::DeleteOrg(org.clone());
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    /// `GET /v1/orgs/{org}/policy` (org-level `require_e2ee` & optional offline
    /// `escrow_pubkey_b64`).
    pub fn get_org_policy(&self, org: &OrgSlug) -> Result<OrgPolicy, HubError> {
        let route = Route::OrgPolicy(org.clone());
        self.transport.json(&route, None)
    }

    /// `PUT /v1/orgs/{org}/policy`
    pub fn update_org_policy(
        &self,
        org: &OrgSlug,
        policy: &OrgPolicy,
    ) -> Result<OrgPolicy, HubError> {
        let route = Route::UpdateOrgPolicy(org.clone());
        let body = serde_json::to_vec(policy)
            .map_err(|e| HubError::Config(format!("cannot encode org policy: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// Offline-safe org policy fetch: falls back to `OrgPolicy::default()` when
    /// offline or if the server does not expose the policy endpoint.
    pub fn get_org_policy_or_default(&self, org: &OrgSlug) -> OrgPolicy {
        self.get_org_policy(org).unwrap_or_default()
    }

    /// `POST /v1/orgs/{org}/members` (`Admin+`)
    pub fn invite_org_member(
        &self,
        org: &OrgSlug,
        email: &str,
        role: WorkspaceRole,
    ) -> Result<MemberRow, HubError> {
        let route = Route::InviteOrgMember(org.clone());
        let body = serde_json::to_vec(&InviteMemberRequest {
            email: email.to_owned(),
            role,
        })
        .map_err(|e| HubError::Config(format!("cannot encode member invite: {e}")))?;
        let reply: MemberReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.member)
    }

    /// `DELETE /v1/orgs/{org}/members/{id}` (`Admin+`)
    pub fn remove_org_member(&self, org: &OrgSlug, member_id: u64) -> Result<(), HubError> {
        let route = Route::RemoveOrgMember(org.clone(), member_id);
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    // --- Holistic Projects & Rolled-Up BOM (1.12) ---

    /// `POST /v1/projects`
    pub fn create_project(&self, req: &CreateProjectRequest) -> Result<ProjectDetail, HubError> {
        req.check()
            .map_err(|e| HubError::Config(format!("invalid create project request: {e}")))?;
        let route = Route::CreateProject;
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode create project request: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}`
    pub fn get_project(&self, project: &ProjectRef) -> Result<ProjectDetail, HubError> {
        let route = Route::ProjectDetail(project.clone());
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper returning `None` on failure.
    pub fn get_project_or_offline(&self, project: &ProjectRef) -> Option<ProjectDetail> {
        self.get_project(project).ok()
    }

    /// Authoritative fail-closed lookup of project + organization E2EE policy
    /// (and existing registered boards) before any multi-board 3D assembly
    /// export, upload, or 3D note creation.
    ///
    /// Any HTTP/network/server error fails closed (`Err`) so callers never
    /// assume plaintext is allowed when policy is unknown.
    pub fn fetch_assembly_e2ee_policy(
        &self,
        project: &ProjectRef,
    ) -> Result<AssemblyE2eePolicy, HubError> {
        let detail = self.get_project(project)?;
        let org_require_e2ee = if let Some(org_slug) = &detail.org_slug {
            self.get_org_policy(org_slug)?.require_e2ee
        } else {
            false
        };
        Ok(AssemblyE2eePolicy {
            project_e2ee_enabled: detail.e2ee_enabled,
            org_slug: detail.org_slug,
            org_require_e2ee,
            visibility: detail.visibility,
            licence: detail.licence,
            existing_boards: detail.boards,
        })
    }

    /// `PATCH /v1/projects/{pub}/{proj}` (`Admin+`)
    pub fn update_project(
        &self,
        project: &ProjectRef,
        req: &UpdateProjectRequest,
    ) -> Result<ProjectDetail, HubError> {
        req.check()
            .map_err(|e| HubError::Config(format!("invalid update project request: {e}")))?;
        let route = Route::UpdateProject(project.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode update project request: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}/members` (`Viewer+`)
    pub fn list_project_members(&self, project: &ProjectRef) -> Result<Vec<MemberRow>, HubError> {
        let route = Route::ProjectMembers(project.clone());
        let reply: ProjectMembersReply = self.transport.json(&route, None)?;
        Ok(reply.members)
    }

    /// `POST /v1/projects/{pub}/{proj}/members` (`Admin+`)
    pub fn invite_project_member(
        &self,
        project: &ProjectRef,
        email: &str,
        role: WorkspaceRole,
    ) -> Result<MemberRow, HubError> {
        let route = Route::InviteProjectMember(project.clone());
        let body = serde_json::to_vec(&InviteMemberRequest {
            email: email.to_owned(),
            role,
        })
        .map_err(|e| HubError::Config(format!("cannot encode project member invite: {e}")))?;
        let reply: MemberReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.member)
    }

    /// `DELETE /v1/projects/{pub}/{proj}/members/{id}` (`Admin+`)
    pub fn remove_project_member(
        &self,
        project: &ProjectRef,
        member_id: u64,
    ) -> Result<(), HubError> {
        let route = Route::RemoveProjectMember(project.clone(), member_id);
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    /// `GET /v1/projects/{pub}/{proj}/boards`
    pub fn list_boards(&self, project: &ProjectRef) -> Result<Vec<BoardSummary>, HubError> {
        let route = Route::ListBoards(project.clone());
        let reply: BoardListReply = self.transport.json(&route, None)?;
        Ok(reply.boards)
    }

    /// `PUT /v1/projects/{pub}/{proj}/boards/{board}` (`Editor+`)
    pub fn upsert_board(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        req: &UpsertBoardRequest,
    ) -> Result<BoardSummary, HubError> {
        req.check()
            .map_err(|e| HubError::Config(format!("invalid board metadata: {e}")))?;
        let route = Route::UpsertBoard(project.clone(), board.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode board request: {e}")))?;
        let reply: BoardReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.board)
    }

    /// `DELETE /v1/projects/{pub}/{proj}/boards/{board}` (`Admin+`)
    pub fn delete_board(&self, project: &ProjectRef, board: &BoardSlug) -> Result<(), HubError> {
        let route = Route::DeleteBoard(project.clone(), board.clone());
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    /// `GET /v1/projects/{pub}/{proj}/bom` (JSON)
    pub fn fetch_project_bom(
        &self,
        project: &ProjectRef,
        assembly_rev: Option<u64>,
    ) -> Result<RolledUpBom, HubError> {
        let route = Route::ProjectBom(
            project.clone(),
            ProjectBomQuery {
                format: BomFormat::Json,
                assembly_rev,
            },
        );
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper returning `None` on failure.
    pub fn fetch_project_bom_or_offline(
        &self,
        project: &ProjectRef,
        assembly_rev: Option<u64>,
    ) -> Option<RolledUpBom> {
        self.fetch_project_bom(project, assembly_rev).ok()
    }

    /// `GET /v1/projects/{pub}/{proj}/bom?format=csv`
    pub fn fetch_project_bom_csv(
        &self,
        project: &ProjectRef,
        assembly_rev: Option<u64>,
    ) -> Result<String, HubError> {
        let route = Route::ProjectBom(
            project.clone(),
            ProjectBomQuery {
                format: BomFormat::Csv,
                assembly_rev,
            },
        );
        let raw = self.transport.request(&route, None, &[])?;
        String::from_utf8(raw)
            .map_err(|e| HubError::Http(format!("project BOM CSV is not valid UTF-8: {e}")))
    }

    // --- Holistic 3D Assemblies & CAS Blobs (1.12–1.15) ---

    /// `PUT /v1/projects/{pub}/{proj}/assemblies/blobs/{sha256}` (`Editor+`).
    /// Verifies that `bytes` matches `sha256` locally before uploading to CAS.
    pub fn upload_assembly_blob(
        &self,
        project: &ProjectRef,
        sha256: &ContentHash,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<AssemblyBlobReceipt, HubError> {
        if bytes.is_empty() {
            return Err(HubError::Config(
                "assembly blob payload must not be empty".into(),
            ));
        }
        let actual = bytes_hash(bytes);
        if &actual != sha256 {
            return Err(HubError::Config(format!(
                "assembly blob SHA-256 mismatch: expected {sha256}, computed {actual}"
            )));
        }
        let ct = if content_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            content_type
        };
        let route = Route::UploadAssemblyBlob(project.clone(), *sha256);
        let raw = self.transport.request(&route, Some((bytes, ct)), &[])?;
        let receipt: AssemblyBlobReceipt = sparksmith_hub_contract::decode_reply(&route, &raw)
            .map_err(|e| HubError::Http(format!("invalid reply for {}: {e}", route.path())))?;
        if receipt.sha256 != *sha256 {
            return Err(HubError::Http(format!(
                "assembly blob receipt hash mismatch: expected {sha256}, got {}",
                receipt.sha256
            )));
        }
        Ok(receipt)
    }

    /// `GET /v1/projects/{pub}/{proj}/assemblies/blobs/{sha256}` (`Viewer+`).
    /// Verifies downloaded CAS bytes match `sha256`.
    pub fn download_assembly_blob(
        &self,
        project: &ProjectRef,
        sha256: &ContentHash,
    ) -> Result<Vec<u8>, HubError> {
        let route = Route::AssemblyBlob(project.clone(), *sha256);
        let raw = self.transport.request(&route, None, &[])?;
        let actual = bytes_hash(&raw);
        if actual != *sha256 {
            return Err(HubError::Http(format!(
                "downloaded assembly blob hash mismatch: expected {sha256}, got {actual}"
            )));
        }
        Ok(raw)
    }

    /// `POST /v1/projects/{pub}/{proj}/assemblies` (`Editor+`).
    /// Publishes an immutable holistic 3D product assembly snapshot.
    pub fn create_assembly(
        &self,
        project: &ProjectRef,
        req: &CreateAssemblyRequest,
    ) -> Result<AssemblySnapshotReply, HubError> {
        req.check()
            .map_err(|e| HubError::Config(format!("invalid create assembly request: {e}")))?;
        let route = Route::CreateAssembly(project.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode create assembly request: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}/assemblies` (`Viewer+`).
    pub fn list_assemblies(&self, project: &ProjectRef) -> Result<Vec<AssemblySummary>, HubError> {
        let route = Route::ListAssemblies(project.clone());
        let reply: AssemblyListReply = self.transport.json(&route, None)?;
        reply
            .check()
            .map_err(|e| HubError::Http(format!("invalid assembly list reply: {e}")))?;
        Ok(reply.assemblies)
    }

    /// Offline-safe wrapper returning empty when offline or signed out.
    pub fn list_assemblies_or_empty(&self, project: &ProjectRef) -> Vec<AssemblySummary> {
        self.list_assemblies(project).unwrap_or_default()
    }

    /// `GET /v1/projects/{pub}/{proj}/assemblies/{rev}` (`Viewer+`).
    pub fn get_assembly(
        &self,
        project: &ProjectRef,
        rev: AssemblyRev,
    ) -> Result<AssemblySnapshotReply, HubError> {
        let route = Route::AssemblyDetail(project.clone(), rev);
        self.transport.json(&route, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::{WAIT, accept_within};
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[allow(clippy::type_complexity)]
    fn run_mock_server(
        responses: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> Result<(String, std::thread::JoinHandle<Vec<(String, String)>>), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base = format!("http://{addr}");
        let handle = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for (status, content_type, body) in responses {
                let Some(mut stream) = accept_within(&listener, WAIT) else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head_str = String::from_utf8_lossy(&buf);
                if let Some(first) = head_str.split("\r\n").next() {
                    let mut parts = first.split_whitespace();
                    if let (Some(m), Some(t)) = (parts.next(), parts.next()) {
                        lines.push((m.to_owned(), t.to_owned()));
                    }
                }
                let reason = if status == 204 { "No Content" } else { "OK" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                if !body.is_empty() {
                    let _ = stream.write_all(&body);
                }
                let _ = stream.flush();
            }
            lines
        });
        Ok((base, handle))
    }

    #[test]
    fn orgs_holistic_projects_members_and_bom_json_csv_wire_exact() -> TestResult {
        let org_obj = r#"{ "id": 1, "slug": "acme-hw", "name": "Acme Hardware", "role": "owner", "seats": 3, "editor_seats_limit": 9, "editor_seats_used": 2, "project_count": 1, "member_count": 2, "created_at": 1765100000 }"#;
        let member_obj = r#"{ "id": 4, "email": "alice@company-b.com", "account_id": "acct_b", "display_name": "Alice", "role": "reviewer", "created_at": 1765100100, "accepted_at": 1765100200 }"#;
        let proj_summary = r#"{ "project": { "publisher": "acme", "project": "drone-v2" }, "title": "Drone v2", "description": "Multi-board UAV", "visibility": "private", "org_slug": "acme-hw", "board_count": 2, "doc_count": 1, "member_count": 2, "open_notes": 1, "updated_at": 1765200500 }"#;
        let board_obj = format!(
            r#"{{ "board": "esc", "title": "4-in-1 ESC", "role": "Motor ESC", "substrate": "rigid", "quantity_per_unit": 4, "latest_sha256": "{SAMPLE_SHA}", "latest_uploaded_at": 1765200100, "revisions": 3, "open_notes": 1, "approved_reviews": 1 }}"#
        );
        let project_detail = format!(
            r#"{{
              "project": {{ "publisher": "acme", "project": "drone-v2" }},
              "title": "Drone v2",
              "description": "Multi-board UAV",
              "visibility": "private",
              "org_slug": "acme-hw",
              "role": "owner",
              "boards": [{board_obj}],
              "members": [{member_obj}],
              "docs": [{{ "id": 1, "slug": "interconnect", "title": "Harness & Interconnect", "author_email": "bob@acme.com", "created_at": 1765200100, "updated_at": 1765200200, "asset_count": 0 }}],
              "e2ee_enabled": false,
              "open_notes": 1,
              "review_counts": {{ "approved": 1, "changes_requested": 0 }},
              "updated_at": 1765200500
            }}"#
        );
        let bom_json = r#"{
          "project": "acme/drone-v2",
          "assembly_rev": 1,
          "boards_included": 2,
          "unique_lines": 18,
          "total_fitted_parts": 31,
          "lines": [{
            "key": "passives/r-10k-0402",
            "part": "passives/r-10k-0402",
            "summary": "10k 1% 0402",
            "fitted": true,
            "total_quantity": 6,
            "boards": [{
              "board": "main",
              "board_role": "Main Controller",
              "quantity_per_unit": 1,
              "board_quantity": 2,
              "designators": ["R1", "R2"]
            }]
          }]
        }"#;
        let bom_csv = "part,summary,fitted,total_quantity,boards\npassives/r-10k-0402,10k 1% 0402,true,6,\"main (R1, R2)\"\n";

        let (base, handle) = run_mock_server(vec![
            (
                200,
                "application/json",
                format!(r#"{{ "orgs": [{org_obj}] }}"#).into_bytes(),
            ),
            (
                200,
                "application/json",
                format!(r#"{{ "org": {org_obj} }}"#).into_bytes(),
            ),
            (
                200,
                "application/json",
                format!(r#"{{ "org": {org_obj}, "members": [{member_obj}], "projects": [{proj_summary}] }}"#)
                    .into_bytes(),
            ),
            (
                200,
                "application/json",
                format!(r#"{{ "member": {member_obj} }}"#).into_bytes(),
            ),
            (204, "application/json", Vec::new()),
            (200, "application/json", project_detail.into_bytes()),
            (
                200,
                "application/json",
                format!(r#"{{ "board": {board_obj} }}"#).into_bytes(),
            ),
            (204, "application/json", Vec::new()),
            (
                200,
                "application/json",
                format!(r#"{{ "member": {member_obj} }}"#).into_bytes(),
            ),
            (204, "application/json", Vec::new()),
            (200, "application/json", bom_json.as_bytes().to_vec()),
            (200, "text/csv; charset=utf-8", bom_csv.as_bytes().to_vec()),
        ])?;

        let client = HubOrgClient::new(&base, Secret::new("ssp_org_token").ok_or("token")?)?;
        let org = OrgSlug::parse("acme-hw").ok_or("org")?;
        let drone_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        };
        let esc_slug = BoardSlug::parse("esc").ok_or("board")?;

        let orgs = client.list_orgs()?;
        assert_eq!(orgs.len(), 1);
        assert_eq!(orgs[0].editor_seats_limit, 9);

        let created_org = client.create_org("acme-hw", "Acme Hardware")?;
        assert_eq!(created_org.slug, "acme-hw");

        let detail = client.get_org(&org)?;
        assert_eq!(detail.projects.len(), 1);
        assert_eq!(detail.members[0].role, WorkspaceRole::Reviewer);

        let invited =
            client.invite_org_member(&org, "alice@company-b.com", WorkspaceRole::Reviewer)?;
        assert_eq!(invited.id, 4);
        client.remove_org_member(&org, 4)?;

        let proj_detail = client.get_project(&drone_ref)?;
        assert_eq!(proj_detail.boards.len(), 1);
        assert_eq!(proj_detail.boards[0].quantity_per_unit, 4);

        let saved_board = client.upsert_board(
            &drone_ref,
            &esc_slug,
            &UpsertBoardRequest {
                title: "4-in-1 ESC".into(),
                role: Some("Motor ESC".into()),
                substrate: sparksmith_hub_contract::assembly::BoardSubstrateKind::Rigid,
                quantity_per_unit: Some(4),
            },
        )?;
        assert_eq!(saved_board.role, "Motor ESC");
        client.delete_board(&drone_ref, &esc_slug)?;

        let proj_member = client.invite_project_member(
            &drone_ref,
            "alice@company-b.com",
            WorkspaceRole::Reviewer,
        )?;
        assert_eq!(proj_member.email, "alice@company-b.com");
        client.remove_project_member(&drone_ref, 4)?;

        let bom = client.fetch_project_bom(&drone_ref, None)?;
        assert_eq!(bom.boards_included, 2);
        assert_eq!(bom.total_fitted_parts, 31);
        assert_eq!(bom.lines[0].boards[0].designators, vec!["R1", "R2"]);

        let csv = client.fetch_project_bom_csv(&drone_ref, None)?;
        assert!(csv.contains("passives/r-10k-0402"));

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 12);
        assert_eq!(recorded[0], ("GET".into(), "/v1/orgs".into()));
        assert_eq!(recorded[1], ("POST".into(), "/v1/orgs".into()));
        assert_eq!(
            recorded[5],
            ("GET".into(), "/v1/projects/acme/drone-v2".into())
        );
        assert_eq!(
            recorded[6],
            ("PUT".into(), "/v1/projects/acme/drone-v2/boards/esc".into())
        );
        assert_eq!(
            recorded[10],
            ("GET".into(), "/v1/projects/acme/drone-v2/bom".into())
        );
        assert_eq!(
            recorded[11],
            (
                "GET".into(),
                "/v1/projects/acme/drone-v2/bom?format=csv".into()
            )
        );
        Ok(())
    }

    #[test]
    fn offline_optional_constructor_is_silent() {
        assert!(HubOrgClient::from_keychain_optional("").is_none());
    }

    #[test]
    fn assembly_blob_create_list_and_get_wire_exact() -> TestResult {
        let glb_bytes = b"glTF\x02\x00\x00\x00mock-assembly-glb-payload";
        let glb_sha = bytes_hash(glb_bytes);
        let glb_sha_str = glb_sha.to_string();
        let board_sha = ContentHash::parse(SAMPLE_SHA).ok_or("board sha")?;

        let blob_receipt = format!(
            r#"{{ "sha256": "{glb_sha_str}", "bytes": {} }}"#,
            glb_bytes.len()
        );
        let snapshot_reply = format!(
            r#"{{
              "rev": 3,
              "assembly_manifest": {{ "format": "sparksmith/assembly", "version": 1, "name": "drone-stack" }},
              "child_pins": [{{
                "kind": "pcb",
                "id": "main",
                "board": "main",
                "revision_sha256": "{SAMPLE_SHA}",
                "substrate": "rigid",
                "transform_mm_deg": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
              }}],
              "preview_glb_sha256": "{glb_sha_str}",
              "erc_report": {{ "passed": true }},
              "unified_bom": {{ "lines": [] }},
              "net_index": {{ "nets": [] }},
              "created_at": 1765201000,
              "author_email": "alice@acme.com"
            }}"#
        );
        let list_reply = format!(
            r#"{{
              "assemblies": [{{
                "rev": 3,
                "preview_glb_sha256": "{glb_sha_str}",
                "pcb_count": 2,
                "mechanical_count": 1,
                "erc_errors": 0,
                "created_at": 1765201000,
                "author_email": "alice@acme.com"
              }}]
            }}"#
        );

        let (base, handle) = run_mock_server(vec![
            (200, "application/json", blob_receipt.into_bytes()),
            (200, "application/json", snapshot_reply.clone().into_bytes()),
            (200, "application/json", list_reply.into_bytes()),
            (200, "application/json", snapshot_reply.into_bytes()),
            (200, "model/gltf-binary", glb_bytes.to_vec()),
        ])?;

        let client = HubOrgClient::new(&base, Secret::new("ssp_asm_token").ok_or("token")?)?;
        let drone_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        };

        // Reject mismatched SHA-256 locally before hitting the wire.
        let bad_upload =
            client.upload_assembly_blob(&drone_ref, &board_sha, glb_bytes, "model/gltf-binary");
        assert!(bad_upload.is_err());

        let receipt =
            client.upload_assembly_blob(&drone_ref, &glb_sha, glb_bytes, "model/gltf-binary")?;
        assert_eq!(receipt.sha256, glb_sha);
        assert_eq!(receipt.bytes, glb_bytes.len() as u64);

        let req = CreateAssemblyRequest {
            assembly_manifest: serde_json::json!({
                "format": "sparksmith/assembly",
                "version": 1,
                "name": "drone-stack",
            }),
            child_pins: vec![AssemblyPin::Pcb {
                id: "main".into(),
                board: BoardSlug::main(),
                revision_sha256: board_sha,
                substrate: BoardSubstrateKind::Rigid,
                transform_mm_deg: [0.0; 6],
                quantity_per_unit: None,
                role: None,
            }],
            preview_glb_sha256: glb_sha,
            erc_report: Some(serde_json::json!({ "passed": true })),
            unified_bom: Some(serde_json::json!({ "lines": [] })),
            net_index: Some(serde_json::json!({ "nets": [] })),
            e2ee: None,
        };
        let snap = client.create_assembly(&drone_ref, &req)?;
        assert_eq!(snap.rev, 3);
        assert_eq!(snap.preview_glb_sha256, glb_sha);

        let list = client.list_assemblies(&drone_ref)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].rev, 3);
        assert_eq!(list[0].pcb_count, 2);
        assert_eq!(list[0].mechanical_count, 1);

        let fetched = client.get_assembly(&drone_ref, AssemblyRev::Latest)?;
        assert_eq!(fetched.rev, 3);

        let downloaded = client.download_assembly_blob(&drone_ref, &glb_sha)?;
        assert_eq!(downloaded, glb_bytes);

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 5);
        assert_eq!(
            recorded[0],
            (
                "PUT".into(),
                format!("/v1/projects/acme/drone-v2/assemblies/blobs/{glb_sha_str}")
            )
        );
        assert_eq!(
            recorded[1],
            (
                "POST".into(),
                "/v1/projects/acme/drone-v2/assemblies".into()
            )
        );
        assert_eq!(
            recorded[2],
            ("GET".into(), "/v1/projects/acme/drone-v2/assemblies".into())
        );
        assert_eq!(
            recorded[3],
            (
                "GET".into(),
                "/v1/projects/acme/drone-v2/assemblies/latest".into()
            )
        );
        assert_eq!(
            recorded[4],
            (
                "GET".into(),
                format!("/v1/projects/acme/drone-v2/assemblies/blobs/{glb_sha_str}")
            )
        );
        Ok(())
    }

    #[test]
    fn assembly_e2ee_policy_checks_project_org_and_fails_closed_on_error() -> TestResult {
        let drone_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        };
        let make_detail = |e2ee_enabled: bool, org_slug: Option<&str>| -> Vec<u8> {
            let org_json = org_slug
                .map(|s| format!(r#""{s}""#))
                .unwrap_or_else(|| "null".to_owned());
            format!(
                r#"{{
                  "project": {{ "publisher": "acme", "project": "drone-v2" }},
                  "title": "Drone v2",
                  "description": "Multi-board UAV",
                  "visibility": "private",
                  "org_slug": {org_json},
                  "role": "owner",
                  "boards": [],
                  "members": [],
                  "docs": [],
                  "e2ee_enabled": {e2ee_enabled},
                  "open_notes": 0,
                  "review_counts": {{ "approved": 0, "changes_requested": 0 }},
                  "updated_at": 1765200500
                }}"#
            )
            .into_bytes()
        };

        // 1. Project with e2ee_enabled = true -> e2ee_enforced() == true.
        // 2. Project with e2ee_enabled = false + org require_e2ee = true -> e2ee_enforced() == true.
        // 3. Org policy lookup 503 -> Err (fail-closed).
        // 4. Project lookup 503 -> Err (fail-closed).
        // 5. Plaintext project + org require_e2ee = false -> e2ee_enforced() == false.
        let (base, handle) = run_mock_server(vec![
            (200, "application/json", make_detail(true, None)),
            (200, "application/json", make_detail(false, Some("acme-hw"))),
            (
                200,
                "application/json",
                br#"{ "require_e2ee": true }"#.to_vec(),
            ),
            (200, "application/json", make_detail(false, Some("acme-hw"))),
            (
                503,
                "application/json",
                br#"{ "error": { "code": "e2ee.assembly_unsupported", "message": "policy unavailable" } }"#
                    .to_vec(),
            ),
            (
                503,
                "application/json",
                br#"{ "error": { "code": "e2ee.required", "message": "policy lookup failed" } }"#
                    .to_vec(),
            ),
            (200, "application/json", make_detail(false, Some("acme-hw"))),
            (
                200,
                "application/json",
                br#"{ "require_e2ee": false }"#.to_vec(),
            ),
        ])?;

        let client = HubOrgClient::new(&base, Secret::new("ssp_e2ee_token").ok_or("token")?)?;

        let p1 = client.fetch_assembly_e2ee_policy(&drone_ref)?;
        assert!(p1.project_e2ee_enabled);
        assert!(p1.e2ee_enforced());

        let p2 = client.fetch_assembly_e2ee_policy(&drone_ref)?;
        assert!(!p2.project_e2ee_enabled);
        assert!(p2.org_require_e2ee);
        assert!(p2.e2ee_enforced());

        let p3_err = client.fetch_assembly_e2ee_policy(&drone_ref);
        assert!(p3_err.is_err(), "org policy failure must fail closed");
        if let Err(err) = p3_err {
            let formatted = format_assembly_hub_error("policy lookup", &err);
            assert!(formatted.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE));
        }

        let p4_err = client.fetch_assembly_e2ee_policy(&drone_ref);
        assert!(p4_err.is_err(), "project policy failure must fail closed");
        if let Err(err) = p4_err {
            let formatted = format_assembly_hub_error("policy lookup", &err);
            assert!(formatted.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE));
        }

        let p5 = client.fetch_assembly_e2ee_policy(&drone_ref)?;
        assert!(!p5.e2ee_enforced());

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 8);
        assert_eq!(
            recorded[2],
            ("GET".into(), "/v1/orgs/acme-hw/policy".into())
        );
        Ok(())
    }
}
