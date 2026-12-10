//! Phase C Organizations, Multi-PCB Programs, Cross-Company Collaborators, and
//! Rolled-Up Multi-Board BOM HTTP client (`sparksmith-hub-contract` 1.8).
//!
//! Offline-first & zero-account invariant:
//! - [`HubOrgClient::from_keychain_optional`] returns `None` silently when
//!   signed out or offline.
//! - `*_or_empty` / `*_or_offline` helpers silently return empty results so
//!   the Org & Program UI stays completely hidden when offline or unsigned-in.
use crate::hub_review::{HubError, HubTransport};
use crate::model::keys::Secret;
use sparksmith_hub_contract::limits::{MAX_ACCOUNT_BYTES, MAX_RESEARCH_DOC_BYTES};
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::review::{
    DocSlug, ResearchDoc, ResearchDocReply, UpsertDocRequest, WorkspaceRole,
};
use sparksmith_hub_contract::route::Route;

pub use sparksmith_hub_contract::org::{
    AddProgramProjectRequest, BomFormat, CreateOrgRequest, CreateProgramRequest,
    InviteMemberRequest, MemberReply, MemberRow, OrgDetailReply, OrgPolicy, OrgReply, OrgSlug,
    OrgSummary, OrgsReply, ProgramBoard, ProgramBoardReply, ProgramDetail, ProgramHeader,
    ProgramOrgRef, ProgramReply, ProgramSlug, ProgramSummary, RolledUpBom, RolledUpBomBoard,
    RolledUpBomLine,
};

/// Synchronous HTTP client for Phase C `/v1/orgs/...` routes on
/// `hub.sparksmith.io`.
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

    /// `GET /v1/orgs/{org}/policy` (contract 1.9: org-level `require_e2ee` &
    /// optional offline `escrow_pubkey_b64`).
    pub fn get_org_policy(&self, org: &OrgSlug) -> Result<OrgPolicy, HubError> {
        let path = format!("/v1/orgs/{org}/policy");
        self.transport.raw_get_json(&path, MAX_ACCOUNT_BYTES)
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

    // --- Multi-PCB Programs ---

    /// `POST /v1/orgs/{org}/programs` (`Editor+`)
    pub fn create_program(
        &self,
        org: &OrgSlug,
        slug: &str,
        name: &str,
        description: &str,
    ) -> Result<ProgramSummary, HubError> {
        let route = Route::CreateProgram(org.clone());
        let body = serde_json::to_vec(&CreateProgramRequest {
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
        })
        .map_err(|e| HubError::Config(format!("cannot encode program request: {e}")))?;
        let reply: ProgramReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.program)
    }

    /// `GET /v1/orgs/{org}/programs/{program}`
    pub fn get_program(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
    ) -> Result<ProgramDetail, HubError> {
        let route = Route::ProgramDetail(org.clone(), program.clone());
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper returning `None` on failure.
    pub fn get_program_or_offline(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
    ) -> Option<ProgramDetail> {
        self.get_program(org, program).ok()
    }

    /// `POST /v1/orgs/{org}/programs/{program}/projects` (`Editor+`)
    pub fn add_program_project(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        req: &AddProgramProjectRequest,
    ) -> Result<ProgramBoard, HubError> {
        let route = Route::AddProgramProject(org.clone(), program.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode add board request: {e}")))?;
        let reply: ProgramBoardReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.board)
    }

    /// `DELETE /v1/orgs/{org}/programs/{program}/projects/{publisher}/{project}` (`Editor+`)
    pub fn remove_program_project(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        project: &ProjectRef,
    ) -> Result<(), HubError> {
        let route = Route::RemoveProgramProject(org.clone(), program.clone(), project.clone());
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    /// `POST /v1/orgs/{org}/programs/{program}/members` (`Admin+`)
    pub fn invite_program_member(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        email: &str,
        role: WorkspaceRole,
    ) -> Result<MemberRow, HubError> {
        let route = Route::InviteProgramMember(org.clone(), program.clone());
        let body = serde_json::to_vec(&InviteMemberRequest {
            email: email.to_owned(),
            role,
        })
        .map_err(|e| HubError::Config(format!("cannot encode program member invite: {e}")))?;
        let reply: MemberReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.member)
    }

    /// `DELETE /v1/orgs/{org}/programs/{program}/members/{id}` (`Admin+`)
    pub fn remove_program_member(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        member_id: u64,
    ) -> Result<(), HubError> {
        let route = Route::RemoveProgramMember(org.clone(), program.clone(), member_id);
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    // --- Rolled-Up Multi-Board BOM ---

    /// `GET /v1/orgs/{org}/programs/{program}/bom` (JSON)
    pub fn fetch_program_bom(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
    ) -> Result<RolledUpBom, HubError> {
        let route = Route::ProgramBom(org.clone(), program.clone(), BomFormat::Json);
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper returning `None` on failure.
    pub fn fetch_program_bom_or_offline(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
    ) -> Option<RolledUpBom> {
        self.fetch_program_bom(org, program).ok()
    }

    /// `GET /v1/orgs/{org}/programs/{program}/bom?format=csv`
    pub fn fetch_program_bom_csv(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
    ) -> Result<String, HubError> {
        let route = Route::ProgramBom(org.clone(), program.clone(), BomFormat::Csv);
        let raw = self.transport.request(&route, None, &[])?;
        String::from_utf8(raw)
            .map_err(|e| HubError::Http(format!("program BOM CSV is not valid UTF-8: {e}")))
    }

    // --- Program Research Docs ---

    /// `GET /v1/orgs/{org}/programs/{program}/docs/{slug}`
    pub fn get_program_doc(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        slug: &DocSlug,
    ) -> Result<ResearchDoc, HubError> {
        let route = Route::ProgramDoc(org.clone(), program.clone(), slug.clone());
        let reply: ResearchDocReply = self.transport.json(&route, None)?;
        Ok(reply.doc)
    }

    /// `PUT /v1/orgs/{org}/programs/{program}/docs/{slug}` (`Editor+`, max 512 KiB)
    pub fn upsert_program_doc(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        slug: &DocSlug,
        title: &str,
        body_md: &str,
    ) -> Result<ResearchDoc, HubError> {
        let route = Route::UpsertProgramDoc(org.clone(), program.clone(), slug.clone());
        let body = serde_json::to_vec(&UpsertDocRequest {
            title: title.to_owned(),
            body_md: body_md.to_owned(),
        })
        .map_err(|e| HubError::Config(format!("cannot encode program doc: {e}")))?;
        if (body.len() as u64) > MAX_RESEARCH_DOC_BYTES {
            return Err(HubError::Config(format!(
                "program research doc exceeds {} bytes",
                MAX_RESEARCH_DOC_BYTES
            )));
        }
        let reply: ResearchDocReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.doc)
    }

    /// `DELETE /v1/orgs/{org}/programs/{program}/docs/{slug}` (`Editor+`)
    pub fn delete_program_doc(
        &self,
        org: &OrgSlug,
        program: &ProgramSlug,
        slug: &DocSlug,
    ) -> Result<(), HubError> {
        let route = Route::DeleteProgramDoc(org.clone(), program.clone(), slug.clone());
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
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
    fn phase_c_orgs_programs_members_bom_json_csv_and_docs_wire_exact() -> TestResult {
        let org_obj = r#"{ "id": 1, "slug": "acme-hw", "name": "Acme Hardware", "role": "owner", "seats": 3, "editor_seats_limit": 9, "editor_seats_used": 2, "program_count": 1, "member_count": 2, "created_at": 1765100000 }"#;
        let member_obj = r#"{ "id": 4, "email": "alice@company-b.com", "account_id": "acct_b", "display_name": "Alice", "role": "reviewer", "created_at": 1765100100, "accepted_at": 1765100200 }"#;
        let prog_summary = r#"{ "id": 1, "slug": "drone-v2", "name": "Drone v2", "description": "Multi-board UAV", "board_count": 2, "doc_count": 1, "member_count": 2, "updated_at": 1765200500 }"#;
        let board_obj = format!(
            r#"{{ "project": {{ "publisher": "acme", "project": "esc-4in1" }}, "board_role": "Motor ESC", "quantity_per_unit": 4, "visibility": "private", "latest_sha256": "{SAMPLE_SHA}", "latest_uploaded_at": 1765200100, "revisions": 3, "open_notes": 1, "approved_reviews": 1 }}"#
        );
        let program_detail = format!(
            r#"{{
              "org": {{ "id": 1, "slug": "acme-hw", "name": "Acme Hardware" }},
              "program": {{ "id": 1, "slug": "drone-v2", "name": "Drone v2", "description": "Multi-board UAV", "role": "owner" }},
              "boards": [{board_obj}],
              "members": [{member_obj}],
              "docs": [{{ "id": 1, "slug": "interconnect", "title": "Harness & Interconnect", "author_email": "bob@acme.com", "created_at": 1765200100, "updated_at": 1765200200, "asset_count": 0 }}]
            }}"#
        );
        let bom_json = r#"{
          "program": "drone-v2",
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
              "project": "acme/flight-ctrl",
              "board_role": "Main Controller",
              "quantity_per_unit": 1,
              "board_quantity": 2,
              "designators": ["R1", "R2"]
            }]
          }]
        }"#;
        let bom_csv = "part,summary,fitted,total_quantity,boards\npassives/r-10k-0402,10k 1% 0402,true,6,\"acme/flight-ctrl (R1, R2)\"\n";
        let prog_doc = r##"{ "doc": { "id": 1, "slug": "interconnect", "title": "Harness", "body_md": "# Interconnect", "author_email": "bob@acme.com", "created_at": 1765200100, "updated_at": 1765200200, "assets": [] } }"##;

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
                format!(r#"{{ "org": {org_obj}, "members": [{member_obj}], "programs": [{prog_summary}] }}"#)
                    .into_bytes(),
            ),
            (
                200,
                "application/json",
                format!(r#"{{ "member": {member_obj} }}"#).into_bytes(),
            ),
            (204, "application/json", Vec::new()),
            (
                200,
                "application/json",
                format!(r#"{{ "program": {prog_summary} }}"#).into_bytes(),
            ),
            (200, "application/json", program_detail.into_bytes()),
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
            (200, "application/json", prog_doc.as_bytes().to_vec()),
            (200, "application/json", prog_doc.as_bytes().to_vec()),
            (204, "application/json", Vec::new()),
        ])?;

        let client = HubOrgClient::new(&base, Secret::new("ssp_org_token").ok_or("token")?)?;
        let org = OrgSlug::parse("acme-hw").ok_or("org")?;
        let prog = ProgramSlug::parse("drone-v2").ok_or("prog")?;
        let doc_slug = DocSlug::parse("interconnect").ok_or("doc")?;
        let esc_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("esc-4in1").ok_or("proj")?,
        };

        let orgs = client.list_orgs()?;
        assert_eq!(orgs.len(), 1);
        assert_eq!(orgs[0].editor_seats_limit, 9);

        let created_org = client.create_org("acme-hw", "Acme Hardware")?;
        assert_eq!(created_org.slug, "acme-hw");

        let detail = client.get_org(&org)?;
        assert_eq!(detail.programs.len(), 1);
        assert_eq!(detail.members[0].role, WorkspaceRole::Reviewer);

        let invited =
            client.invite_org_member(&org, "alice@company-b.com", WorkspaceRole::Reviewer)?;
        assert_eq!(invited.id, 4);
        client.remove_org_member(&org, 4)?;

        let created_prog =
            client.create_program(&org, "drone-v2", "Drone v2", "Multi-board UAV")?;
        assert_eq!(created_prog.board_count, 2);

        let prog_detail = client.get_program(&org, &prog)?;
        assert_eq!(prog_detail.boards.len(), 1);
        assert_eq!(prog_detail.boards[0].quantity_per_unit, 4);

        let added = client.add_program_project(
            &org,
            &prog,
            &AddProgramProjectRequest {
                publisher: esc_ref.publisher.clone(),
                project: esc_ref.project.clone(),
                board_role: "Motor ESC".into(),
                quantity_per_unit: 4,
            },
        )?;
        assert_eq!(added.board_role, "Motor ESC");
        client.remove_program_project(&org, &prog, &esc_ref)?;

        let prog_member = client.invite_program_member(
            &org,
            &prog,
            "alice@company-b.com",
            WorkspaceRole::Reviewer,
        )?;
        assert_eq!(prog_member.email, "alice@company-b.com");
        client.remove_program_member(&org, &prog, 4)?;

        let bom = client.fetch_program_bom(&org, &prog)?;
        assert_eq!(bom.boards_included, 2);
        assert_eq!(bom.total_fitted_parts, 31);
        assert_eq!(bom.lines[0].boards[0].designators, vec!["R1", "R2"]);

        let csv = client.fetch_program_bom_csv(&org, &prog)?;
        assert!(csv.contains("passives/r-10k-0402"));

        let doc = client.get_program_doc(&org, &prog, &doc_slug)?;
        assert_eq!(doc.slug, "interconnect");
        let saved_doc =
            client.upsert_program_doc(&org, &prog, &doc_slug, "Harness", "# Interconnect")?;
        assert_eq!(saved_doc.title, "Harness");
        client.delete_program_doc(&org, &prog, &doc_slug)?;

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 16);
        assert_eq!(recorded[0], ("GET".into(), "/v1/orgs".into()));
        assert_eq!(recorded[1], ("POST".into(), "/v1/orgs".into()));
        assert_eq!(
            recorded[11],
            (
                "GET".into(),
                "/v1/orgs/acme-hw/programs/drone-v2/bom".into()
            )
        );
        assert_eq!(
            recorded[12],
            (
                "GET".into(),
                "/v1/orgs/acme-hw/programs/drone-v2/bom?format=csv".into()
            )
        );
        assert_eq!(
            recorded[15],
            (
                "DELETE".into(),
                "/v1/orgs/acme-hw/programs/drone-v2/docs/interconnect".into()
            )
        );
        Ok(())
    }

    #[test]
    fn offline_optional_constructor_is_silent() {
        assert!(HubOrgClient::from_keychain_optional("").is_none());
    }
}
