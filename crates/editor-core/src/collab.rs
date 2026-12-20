//! Paid-tier cooperative editing engine: optimistic local execution with
//! deterministic server-ordered rebase via [`crate::Engine::fork`], per-user
//! compensating undo/redo, disjoint ID leases, local-only boundaries (private
//! drafts and derived fill copper), and role permission ceiling enforcement.
//!
//! Offline-first invariant: local-only projects never construct a
//! [`CollabSession`] and never set [`crate::LocalIdLease`], preserving
//! sequential local ID allocation and zero network dependencies.
use crate::commands::{InstanceCommand, LibraryCommand, Outcome};
use crate::diagnostics::{Error, Result};
use crate::format;
use crate::ids::{ContentHash, DefinitionId, Id, ModelRef};
use crate::instances::blocks::BlockCommand;
use crate::layout::LayoutCommand;
use crate::library::{Definition, Drafts, PackageModel};
use crate::model::{LocalIdLease, Project, WireEnd};
use crate::permission::Class;
use crate::schematic::{SchematicCommand, WireTarget};
use crate::{Engine, Evaluators, MAX_UNDO, Operation, Query, QueryResult};
use serde::{Deserialize, Serialize};
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::status::codes;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

pub use sparksmith_hub_contract::collab::{CollabOpEnvelope, CollabPresence, CollabRole, IdLease};

/// Typed operation payload carried inside [`CollabOpEnvelope`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollabOpPayload {
    pub operation: Operation,
    /// Author's disjoint ID lease cursor immediately before this operation
    /// executed. Replaying with this cursor ensures every participant
    /// allocates identical IDs for the same confirmed sequence order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_lease: Option<IdLease>,
    /// Content-addressed binary asset hashes pre-uploaded out-of-band via
    /// `Route::CollabAssetPut` before this operation was broadcast.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<ContentHash>,
    /// Exact draft items published by `LibraryCommand::Publish` or
    /// `LibraryCommand::PublishWithParts`. Private drafts never leave the
    /// authoring client until publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_drafts: Option<Drafts>,
}

/// One optimistic local operation awaiting server confirmation.
#[derive(Clone, Debug)]
pub struct PendingOp {
    pub client_op_id: String,
    pub payload: CollabOpPayload,
    pub sent_at: u64,
}

/// A pending local operation that could not cleanly rebase after a remote
/// confirmed operation changed overlapping design state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseConflict {
    pub client_op_id: String,
    pub command: &'static str,
    pub reason: String,
}

/// Result of applying a local operation in a [`CollabSession`].
#[derive(Clone, Debug)]
pub struct LocalApplyResult {
    pub outcome: Outcome,
    /// `Some(envelope)` when the operation must be broadcast to the room;
    /// `None` when the operation stayed strictly local (private `Drafts`).
    pub broadcast: Option<CollabOpEnvelope<CollabOpPayload>>,
}

/// Summary of applying one server-sequenced remote envelope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteApplyReport {
    pub server_seq: u64,
    /// True when this envelope confirmed one of our own pending local ops.
    pub acknowledged_local: bool,
    /// True when `envelope.seq` was already applied and skipped idempotently.
    pub duplicate: bool,
    /// Any pending local ops dropped cleanly because they conflicted with
    /// the newly confirmed state.
    pub conflicts: Vec<RebaseConflict>,
}

/// One per-user compensating undo/redo step. Unlike local snapshot undo,
/// cooperative undo applies and broadcasts inverse domain operations so
/// concurrent edits from peers are preserved.
#[derive(Clone, Debug)]
struct CompensatingEntry {
    title: &'static str,
    inverse: Vec<Operation>,
    forward: Vec<Operation>,
}

/// One entry in the per-user cooperative undo stack.
///
/// Operations that have no compensating inverse record an explicit barrier so
/// `undo_local` refuses cleanly rather than silently leapfrogging over a
/// non-invertible edit to undo an earlier edit underneath it.
#[derive(Clone, Debug)]
enum UndoStep {
    Invertible(CompensatingEntry),
    NonInvertible {
        title: &'static str,
        command: &'static str,
    },
}

/// Whether `role` is permitted to execute `operation` locally.
///
/// `CollabRole::Viewer` enforces a strict read-only ceiling
/// (`Class::Read | Class::Show`).
pub fn role_allows_operation(role: CollabRole, operation: &Operation) -> bool {
    match role {
        CollabRole::Owner | CollabRole::Editor => true,
        CollabRole::Viewer => matches!(operation.class(), Class::Read | Class::Show),
    }
}

/// Whether `operation` belongs strictly to private local authoring state
/// (`Drafts`) and must never be broadcast to peers until publish.
///
/// Operations that mutate `document.project.library` or
/// `document.project.library.assets` (such as `ImportModel`, `PackArtwork`,
/// `PackageFromGenerator`, or `DraftPart` with datasheet ratings that import
/// standard fields) are NOT local-only: they must replicate and survive remote
/// rebase.
pub fn is_local_only_operation(operation: &Operation) -> bool {
    match operation {
        Operation::Library(command) => {
            matches!(
                command,
                LibraryCommand::NewDraft { .. }
                    | LibraryCommand::DraftFrom { .. }
                    | LibraryCommand::DraftClosure { .. }
                    | LibraryCommand::Edit { .. }
                    | LibraryCommand::DiscardDraft { .. }
                    | LibraryCommand::SetGrid { .. }
                    | LibraryCommand::SetSymbolConventions { .. }
                    | LibraryCommand::RestyleSymbol { .. }
                    | LibraryCommand::EditGraphics { .. }
                    | LibraryCommand::EditFootprint { .. }
                    | LibraryCommand::FootprintFromPads(_)
                    | LibraryCommand::AssignTerminals { .. }
                    | LibraryCommand::Duplicate { .. }
                    | LibraryCommand::EditPackage { .. }
                    | LibraryCommand::FitLeads { .. }
                    | LibraryCommand::PinoutApply(_)
            ) || matches!(
                command,
                LibraryCommand::DraftPart { datasheet, .. }
                    if datasheet.as_ref().is_none_or(|d| d.ratings.is_empty())
            )
        }
        _ => false,
    }
}

/// Deterministic canonical JSON representation of a project suitable for
/// cross-client convergence checks: collections sorted by key, transient
/// leases cleared, and locally derived fill copper omitted.
pub fn canonical_project_json(project: &Project) -> Result<Vec<u8>> {
    let mut clean = project.clone();
    clean.clear_id_lease();
    for fill in clean.fills.iter_mut() {
        fill.computed = None;
    }
    format::order::sort(&mut clean);
    Ok(serde_json::to_vec(&clean)?)
}

/// SHA-256 content hash of [`canonical_project_json`].
pub fn canonical_project_sha256(project: &Project) -> Result<ContentHash> {
    let bytes = canonical_project_json(project)?;
    Ok(bytes_hash(&bytes))
}

/// Cooperative editing session layered over [`Engine`].
///
/// Maintains:
/// - `confirmed`: the last server-ordered [`Project`] state (`last_server_seq`)
/// - `view`: optimistic local [`Engine`] = `confirmed` + rebased `pending_local` +
///   local-only private `Drafts` and locally computed copper pours
/// - `pending_local`: unconfirmed operations awaiting server echo
/// - per-user compensating undo/redo stacks (never clobbering peers)
pub struct CollabSession {
    room_id: String,
    session_id: String,
    role: CollabRole,
    base_revision: ContentHash,
    last_server_seq: u64,
    confirmed: Engine,
    view: Engine,
    pending_local: VecDeque<PendingOp>,
    id_lease: Option<LocalIdLease>,
    next_client_op_seq: u64,
    undo_stack: Vec<UndoStep>,
    redo_stack: Vec<CompensatingEntry>,
    conflicts: Vec<RebaseConflict>,
}

impl CollabSession {
    /// Create a new cooperative session anchored at `base_engine`.
    pub fn new(
        room_id: impl Into<String>,
        session_id: impl Into<String>,
        role: CollabRole,
        base_revision: ContentHash,
        initial_seq: u64,
        id_lease: Option<IdLease>,
        base_engine: Engine,
    ) -> Self {
        let mut confirmed = base_engine.fork();
        confirmed.clear_history();
        Arc::make_mut(&mut confirmed.document.project).clear_id_lease();
        confirmed.document.drafts = Arc::default();

        let mut view = base_engine;
        view.clear_history();
        Arc::make_mut(&mut view.document.project).clear_id_lease();

        let local_lease = if role.can_edit() {
            id_lease.map(LocalIdLease::from_contract)
        } else {
            None
        };

        Self {
            room_id: room_id.into(),
            session_id: session_id.into(),
            role,
            base_revision,
            last_server_seq: initial_seq,
            confirmed,
            view,
            pending_local: VecDeque::new(),
            id_lease: local_lease,
            next_client_op_seq: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            conflicts: Vec::new(),
        }
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn role(&self) -> CollabRole {
        self.role
    }

    pub fn base_revision(&self) -> ContentHash {
        self.base_revision
    }

    pub fn last_server_seq(&self) -> u64 {
        self.last_server_seq
    }

    /// The server-confirmed [`Project`] at `last_server_seq`.
    pub fn confirmed(&self) -> &Project {
        self.confirmed.project()
    }

    /// The live optimistic [`Project`] shown in the UI (`confirmed` +
    /// rebased `pending_local` + local derived fills).
    pub fn project(&self) -> &Project {
        self.view.project()
    }

    /// The live optimistic [`Engine`], including local private `Drafts`.
    pub fn engine(&self) -> &Engine {
        &self.view
    }

    pub fn pending_local(&self) -> &VecDeque<PendingOp> {
        &self.pending_local
    }

    pub fn pending_count(&self) -> usize {
        self.pending_local.len()
    }

    pub fn id_lease(&self) -> Option<LocalIdLease> {
        self.id_lease
    }

    /// True when an editor's active disjoint ID lease has fewer than
    /// `low_water` IDs remaining (or is missing).
    pub fn needs_lease_renewal(&self, low_water: u64) -> bool {
        if !self.role.can_edit() {
            return false;
        }
        match self.id_lease {
            Some(lease) => lease.remaining() < low_water,
            None => true,
        }
    }

    /// Install a freshly leased disjoint ID range from the relay.
    pub fn renew_lease(&mut self, lease: IdLease) {
        if self.role.can_edit() {
            self.id_lease = Some(LocalIdLease::from_contract(lease));
        }
    }

    /// Recorded rebase conflicts, oldest first.
    pub fn conflicts(&self) -> &[RebaseConflict] {
        &self.conflicts
    }

    pub fn take_conflicts(&mut self) -> Vec<RebaseConflict> {
        std::mem::take(&mut self.conflicts)
    }

    pub fn can_undo(&self) -> bool {
        self.role.can_edit() && matches!(self.undo_stack.last(), Some(UndoStep::Invertible(_)))
    }

    pub fn can_redo(&self) -> bool {
        self.role.can_edit() && !self.redo_stack.is_empty()
    }

    pub fn undo_title(&self) -> Option<&'static str> {
        match self.undo_stack.last() {
            Some(UndoStep::Invertible(entry)) => Some(entry.title),
            _ => None,
        }
    }

    pub fn redo_title(&self) -> Option<&'static str> {
        self.redo_stack.last().map(|entry| entry.title)
    }

    /// Canonical JSON bytes of the current live optimistic project.
    pub fn canonical_project_json(&self) -> Result<Vec<u8>> {
        canonical_project_json(self.project())
    }

    /// Canonical SHA-256 of the current live optimistic project.
    pub fn canonical_project_sha256(&self) -> Result<ContentHash> {
        canonical_project_sha256(self.project())
    }

    /// Canonical SHA-256 of the server-confirmed project.
    pub fn confirmed_project_sha256(&self) -> Result<ContentHash> {
        canonical_project_sha256(self.confirmed())
    }

    /// Run a read-only [`Query`] against the live optimistic view.
    /// Allowed for every [`CollabRole`], including [`CollabRole::Viewer`].
    pub fn query(&self, query: Query) -> Result<QueryResult> {
        self.view.query(query)
    }

    /// Store locally computed copper pours on the live view without
    /// creating a pending op or broadcasting over the network.
    pub fn store_fills_local(
        &mut self,
        results: Vec<(Id, crate::model::fill::FilledCopper)>,
    ) -> Result<usize> {
        let rev = self.view.revision();
        self.view.store_fills(rev, results)
    }

    /// Deterministically recompute and store stale copper pours locally.
    pub fn refill_stale_local(&mut self) -> Result<usize> {
        self.view.refill_stale()
    }

    /// Apply a local [`Operation`] optimistically using default evaluators.
    pub fn apply_local(&mut self, operation: Operation, now_unix: u64) -> Result<LocalApplyResult> {
        self.apply_local_hosted(operation, Vec::new(), now_unix, Evaluators::default())
    }

    /// Apply a local [`Operation`] referencing pre-uploaded CAS `assets`.
    pub fn apply_local_with_assets(
        &mut self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
    ) -> Result<LocalApplyResult> {
        self.apply_local_hosted(operation, assets, now_unix, Evaluators::default())
    }

    /// Apply a local [`Operation`] with explicit host evaluators.
    pub fn apply_local_hosted(
        &mut self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
        evaluators: Evaluators<'_>,
    ) -> Result<LocalApplyResult> {
        self.apply_local_inner(operation, assets, now_unix, evaluators, true)
    }

    fn apply_local_inner(
        &mut self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
        evaluators: Evaluators<'_>,
        record_undo: bool,
    ) -> Result<LocalApplyResult> {
        if !role_allows_operation(self.role, &operation) {
            return Err(Error::Conflict(
                "collab.read_only: viewers have read-only access in this cooperative session"
                    .into(),
            ));
        }

        if is_local_only_operation(&operation) {
            let lease_before = self.id_lease;
            let rev = self.view.revision();
            Arc::make_mut(&mut self.view.document.project).set_id_lease(lease_before);
            let result = self.view.apply_hosted(rev, operation, evaluators);
            let lease_after = self.view.project().id_lease();
            Arc::make_mut(&mut self.view.document.project).clear_id_lease();
            let outcome = result?;
            self.id_lease = lease_after;
            return Ok(LocalApplyResult {
                outcome,
                broadcast: None,
            });
        }

        let published_drafts = extract_published_drafts(&self.view, &operation);
        let before_project = self.view.project().clone();
        let lease_before = self.id_lease;
        let rev = self.view.revision();

        Arc::make_mut(&mut self.view.document.project).set_id_lease(lease_before);
        let result = self.view.apply_hosted(rev, operation.clone(), evaluators);
        let lease_after = self.view.project().id_lease();
        Arc::make_mut(&mut self.view.document.project).clear_id_lease();
        let outcome = result?;
        self.id_lease = lease_after;

        if record_undo {
            if self.undo_stack.len() >= MAX_UNDO {
                self.undo_stack.remove(0);
            }
            if let Some(inverse) =
                compute_inverse(&before_project, self.view.project(), &operation, &outcome)
            {
                self.undo_stack
                    .push(UndoStep::Invertible(CompensatingEntry {
                        title: operation.title(),
                        inverse,
                        forward: vec![operation.clone()],
                    }));
            } else {
                self.undo_stack.push(UndoStep::NonInvertible {
                    title: operation.title(),
                    command: operation.command(),
                });
            }
            self.redo_stack.clear();
        }

        let client_op_id = self.next_client_op_id();
        let payload = CollabOpPayload {
            operation,
            id_lease: lease_before.map(LocalIdLease::to_contract),
            assets,
            published_drafts,
        };
        let envelope = CollabOpEnvelope {
            room_id: self.room_id.clone(),
            seq: 0,
            client_op_id: client_op_id.clone(),
            actor: self.session_id.clone(),
            base_revision: self.base_revision,
            sent_at: now_unix,
            payload: payload.clone(),
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        self.pending_local.push_back(PendingOp {
            client_op_id,
            payload,
            sent_at: now_unix,
        });

        Ok(LocalApplyResult {
            outcome,
            broadcast: Some(envelope),
        })
    }

    /// Per-user compensating undo: generates and broadcasts inverse domain
    /// commands for this user's most recent edit while preserving every
    /// concurrent edit made by peers.
    pub fn undo_local(&mut self, now_unix: u64) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
        self.undo_local_hosted(now_unix, Evaluators::default())
    }

    /// [`Self::undo_local`] with explicit host evaluators.
    pub fn undo_local_hosted(
        &mut self,
        now_unix: u64,
        evaluators: Evaluators<'_>,
    ) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
        if !self.role.can_edit() {
            return Err(Error::Conflict(
                "collab.read_only: viewers cannot undo in a cooperative session".into(),
            ));
        }
        match self.undo_stack.last() {
            None => return Err(Error::History("nothing to undo".into())),
            Some(UndoStep::NonInvertible { title, command }) => {
                return Err(Error::History(format!(
                    "collab.undo_unsupported: '{title}' ({command}) cannot be undone in a cooperative session"
                )));
            }
            Some(UndoStep::Invertible(_)) => {}
        }
        let Some(UndoStep::Invertible(entry)) = self.undo_stack.pop() else {
            return Err(Error::History("nothing to undo".into()));
        };

        // Snapshot session state so multi-op undo is strictly transactional:
        // a mid-loop failure never leaves `view` or `pending_local` half-applied.
        let saved_view = self.view.fork();
        let saved_pending_len = self.pending_local.len();
        let saved_id_lease = self.id_lease;
        let saved_next_client_op_seq = self.next_client_op_seq;

        let mut envelopes = Vec::with_capacity(entry.inverse.len());
        let mut redo_chunks: Vec<Vec<Operation>> = Vec::with_capacity(entry.inverse.len());
        let mut all_inverted = !entry.inverse.is_empty();
        for op in &entry.inverse {
            let before = self.view.project().clone();
            match self.apply_local_inner(op.clone(), Vec::new(), now_unix, evaluators, false) {
                Ok(applied) => {
                    if let Some(inv_back) =
                        compute_inverse(&before, self.view.project(), op, &applied.outcome)
                    {
                        redo_chunks.push(inv_back);
                    } else {
                        all_inverted = false;
                    }
                    if let Some(env) = applied.broadcast {
                        envelopes.push(env);
                    }
                }
                Err(err) => {
                    self.view = saved_view;
                    self.pending_local.truncate(saved_pending_len);
                    self.id_lease = saved_id_lease;
                    self.next_client_op_seq = saved_next_client_op_seq;
                    self.undo_stack.push(UndoStep::Invertible(entry));
                    return Err(err);
                }
            }
        }
        let forward = if all_inverted {
            redo_chunks.reverse();
            redo_chunks.into_iter().flatten().collect()
        } else {
            entry.forward
        };
        self.redo_stack.push(CompensatingEntry {
            title: entry.title,
            inverse: entry.inverse,
            forward,
        });
        Ok(envelopes)
    }

    /// Per-user compensating redo: re-applies and broadcasts this user's
    /// most recently undone edit.
    pub fn redo_local(&mut self, now_unix: u64) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
        self.redo_local_hosted(now_unix, Evaluators::default())
    }

    /// [`Self::redo_local`] with explicit host evaluators.
    pub fn redo_local_hosted(
        &mut self,
        now_unix: u64,
        evaluators: Evaluators<'_>,
    ) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
        if !self.role.can_edit() {
            return Err(Error::Conflict(
                "collab.read_only: viewers cannot redo in a cooperative session".into(),
            ));
        }
        let entry = self
            .redo_stack
            .pop()
            .ok_or_else(|| Error::History("nothing to redo".into()))?;

        // Snapshot session state so multi-op redo is strictly transactional:
        // a mid-loop failure never leaves `view` or `pending_local` half-applied.
        let saved_view = self.view.fork();
        let saved_pending_len = self.pending_local.len();
        let saved_id_lease = self.id_lease;
        let saved_next_client_op_seq = self.next_client_op_seq;

        let mut envelopes = Vec::with_capacity(entry.forward.len());
        let mut inverse_chunks: Vec<Vec<Operation>> = Vec::with_capacity(entry.forward.len());
        let mut all_inverted = !entry.forward.is_empty();
        for op in &entry.forward {
            let before = self.view.project().clone();
            match self.apply_local_inner(op.clone(), Vec::new(), now_unix, evaluators, false) {
                Ok(applied) => {
                    if let Some(inv) =
                        compute_inverse(&before, self.view.project(), op, &applied.outcome)
                    {
                        inverse_chunks.push(inv);
                    } else {
                        all_inverted = false;
                    }
                    if let Some(env) = applied.broadcast {
                        envelopes.push(env);
                    }
                }
                Err(err) => {
                    self.view = saved_view;
                    self.pending_local.truncate(saved_pending_len);
                    self.id_lease = saved_id_lease;
                    self.next_client_op_seq = saved_next_client_op_seq;
                    self.redo_stack.push(entry);
                    return Err(err);
                }
            }
        }
        let inverse = if all_inverted {
            inverse_chunks.reverse();
            inverse_chunks.into_iter().flatten().collect()
        } else {
            entry.inverse
        };
        self.undo_stack
            .push(UndoStep::Invertible(CompensatingEntry {
                title: entry.title,
                inverse,
                forward: entry.forward,
            }));
        Ok(envelopes)
    }

    /// Apply a server-sequenced remote [`CollabOpEnvelope`] to `confirmed`
    /// and deterministically rebase remaining `pending_local` ops via
    /// [`Engine::fork`].
    pub fn apply_remote(
        &mut self,
        envelope: CollabOpEnvelope<CollabOpPayload>,
    ) -> Result<RemoteApplyReport> {
        self.apply_remote_hosted(envelope, Evaluators::default())
    }

    /// [`Self::apply_remote`] with explicit host evaluators.
    pub fn apply_remote_hosted(
        &mut self,
        envelope: CollabOpEnvelope<CollabOpPayload>,
        evaluators: Evaluators<'_>,
    ) -> Result<RemoteApplyReport> {
        if envelope.room_id != self.room_id {
            return Err(Error::Invalid(format!(
                "collab.wrong_room: envelope belongs to room {}, not {}",
                envelope.room_id, self.room_id
            )));
        }
        if envelope.base_revision != self.base_revision {
            return Err(Error::Conflict(format!(
                "{}: envelope base revision {} does not match session base revision {}",
                codes::COLLAB_RESYNC_REQUIRED,
                envelope.base_revision,
                self.base_revision
            )));
        }
        if envelope.seq == 0 {
            return Err(Error::Conflict(format!(
                "{}: server delivered unsequenced op (seq 0)",
                codes::COLLAB_RESYNC_REQUIRED
            )));
        }
        if envelope.seq <= self.last_server_seq {
            return Ok(RemoteApplyReport {
                server_seq: self.last_server_seq,
                acknowledged_local: false,
                duplicate: true,
                conflicts: Vec::new(),
            });
        }
        let expected_seq = self.last_server_seq.checked_add(1).ok_or_else(|| {
            Error::Conflict(format!(
                "{}: server sequence counter overflow at {}",
                codes::COLLAB_RESYNC_REQUIRED,
                self.last_server_seq
            ))
        })?;
        if envelope.seq != expected_seq {
            return Err(Error::Conflict(format!(
                "{}: sequence gap: expected op seq {}, received seq {}",
                codes::COLLAB_RESYNC_REQUIRED,
                expected_seq,
                envelope.seq
            )));
        }

        let mut conflicts = Vec::new();

        // 1. Apply the confirmed operation to `self.confirmed`.
        let apply_res = apply_payload_to_engine(&mut self.confirmed, &envelope.payload, evaluators);
        let confirmed_generated_model: Option<(DefinitionId, ModelRef)> = if apply_res.is_ok()
            && let Operation::Library(LibraryCommand::PackageFromGenerator(req)) =
                &envelope.payload.operation
        {
            confirmed_package_part_file_model(&self.confirmed, req.draft)
                .map(|model| (req.draft, model))
        } else {
            None
        };
        self.confirmed.document.drafts = Arc::default();
        Arc::make_mut(&mut self.confirmed.document.project).clear_id_lease();

        self.last_server_seq = envelope.seq;

        // 2. Match & pop from `pending_local` if this is our own echoed op.
        let mut acknowledged_local = false;
        if let Some(pos) = self
            .pending_local
            .iter()
            .position(|p| p.client_op_id == envelope.client_op_id)
        {
            self.pending_local.remove(pos);
            acknowledged_local = true;
        }

        if let Err(err) = apply_res {
            // Record a clean conflict without corrupting `confirmed`.
            conflicts.push(RebaseConflict {
                client_op_id: envelope.client_op_id.clone(),
                command: envelope.payload.operation.command(),
                reason: err.to_string(),
            });
        }

        // 3. Rebase remaining `pending_local` deterministically onto
        // `confirmed.fork()`, preserving private drafts and local fills.
        let local_drafts = self.view.document.drafts.clone();
        let local_fills: Vec<(Id, crate::model::fill::FilledCopper)> = self
            .view
            .project()
            .fills
            .iter()
            .filter_map(|fill| fill.computed.clone().map(|c| (fill.id, c)))
            .collect();

        let mut rebased = self.confirmed.fork();
        rebased.clear_history();

        // Replay pending ops against clean `rebased` drafts (each op stages its
        // own `published_drafts` snapshot, matching `self.confirmed`), then
        // re-attach `local_drafts` so draft-mutating replicated ops (e.g.
        // `ImportModel`, `PackArtwork`, `PackageFromGenerator`) never duplicate
        // drafts or clobber subsequent local-only draft edits.
        let mut surviving = VecDeque::with_capacity(self.pending_local.len());
        for pending in self.pending_local.drain(..) {
            let res = apply_payload_to_engine(&mut rebased, &pending.payload, evaluators);
            rebased.document.drafts = Arc::default();
            Arc::make_mut(&mut rebased.document.project).clear_id_lease();
            match res {
                Ok(()) => surviving.push_back(pending),
                Err(err) => {
                    conflicts.push(RebaseConflict {
                        client_op_id: pending.client_op_id,
                        command: pending.payload.operation.command(),
                        reason: err.to_string(),
                    });
                }
            }
        }

        rebased.document.drafts = local_drafts;

        // Keep `rebased` drafts valid if our own confirmed publish closed them.
        if acknowledged_local
            && let Operation::Library(
                LibraryCommand::Publish {
                    drafts,
                    close: true,
                }
                | LibraryCommand::PublishWithParts {
                    drafts,
                    close: true,
                    ..
                },
            ) = &envelope.payload.operation
        {
            let closed: BTreeSet<_> = drafts.iter().copied().collect();
            let mut kept = (*rebased.document.drafts).clone();
            kept.items.retain(|item| !closed.contains(&item.id));
            rebased.document.drafts = Arc::new(kept);
        }
        // If our own confirmed `PackageFromGenerator` allocated a different
        // `ModelRef` ID on `confirmed` than on our optimistic `view` (because
        // unrelated local private drafts had shifted `view.next_definition_id`),
        // align the package draft's part-file model ref to the confirmed one.
        if acknowledged_local
            && let Some((pkg_draft, confirmed_model)) = confirmed_generated_model
            && let Some(draft) = rebased.document.drafts.get(pkg_draft)
            && let Definition::Package(pkg) = &draft.definition
            && let PackageModel::PartFile(pf) = &pkg.model
            && pf.model != confirmed_model
            && rebased.project().library.model(pf.model).is_none()
        {
            let mut updated_drafts = (*rebased.document.drafts).clone();
            if let Some(target) = updated_drafts.items.iter_mut().find(|d| d.id == pkg_draft)
                && let Definition::Package(pkg_mut) = &mut target.definition
                && let PackageModel::PartFile(pf_mut) = &mut pkg_mut.model
            {
                pf_mut.model = confirmed_model;
            }
            rebased.document.drafts = Arc::new(updated_drafts);
        }
        // Keep `next_definition_id` above any surviving local private draft lineage.
        if let Some(max_draft) = rebased.document.drafts.items.iter().map(|d| d.id.0).max()
            && max_draft >= rebased.document.project.next_definition_id
        {
            Arc::make_mut(&mut rebased.document.project).next_definition_id =
                max_draft.saturating_add(1);
        }

        // Restore still-valid local derived fill copper without broadcasting.
        if !local_fills.is_empty() {
            let rev = rebased.revision();
            let _ = rebased.store_fills(rev, local_fills);
        }

        self.pending_local = surviving;
        self.view = rebased;
        self.conflicts.extend(conflicts.iter().cloned());

        Ok(RemoteApplyReport {
            server_seq: self.last_server_seq,
            acknowledged_local,
            duplicate: false,
            conflicts,
        })
    }

    /// Re-build outbound envelopes for all currently unconfirmed local ops
    /// (used after WebSocket reconnect to ensure reliable delivery; the
    /// relay deduplicates by `client_op_id`).
    pub fn pending_envelopes(&self) -> Vec<CollabOpEnvelope<CollabOpPayload>> {
        self.pending_local
            .iter()
            .map(|pending| CollabOpEnvelope {
                room_id: self.room_id.clone(),
                seq: 0,
                client_op_id: pending.client_op_id.clone(),
                actor: self.session_id.clone(),
                base_revision: self.base_revision,
                sent_at: pending.sent_at,
                payload: pending.payload.clone(),
                e2ee_epoch: None,
                ciphertext_b64: None,
            })
            .collect()
    }

    fn next_client_op_id(&mut self) -> String {
        let n = self.next_client_op_seq;
        self.next_client_op_seq = self.next_client_op_seq.saturating_add(1);
        format!("{}:{n}", self.session_id)
    }
}

fn apply_payload_to_engine(
    engine: &mut Engine,
    payload: &CollabOpPayload,
    evaluators: Evaluators<'_>,
) -> Result<()> {
    let saved_drafts = if let Some(published) = &payload.published_drafts {
        let prev = engine.document.drafts.clone();
        let prev_next_def = engine.document.project.next_definition_id;
        let mut merged = (*prev).clone();
        for item in &published.items {
            if let Some(existing) = merged.items.iter_mut().find(|d| d.id == item.id) {
                *existing = item.clone();
            } else {
                merged.items.push(item.clone());
            }
        }
        if let Some(max_draft) = merged.items.iter().map(|d| d.id.0).max()
            && max_draft >= engine.document.project.next_definition_id
        {
            Arc::make_mut(&mut engine.document.project).next_definition_id =
                max_draft.saturating_add(1);
        }
        engine.document.drafts = Arc::new(merged);
        Some((prev, prev_next_def))
    } else {
        None
    };

    let lease = payload.id_lease.map(LocalIdLease::from_contract);
    Arc::make_mut(&mut engine.document.project).set_id_lease(lease);
    let rev = engine.revision();
    let mut operation = payload.operation.clone();
    // Local `Engine::revision()` diverges across peers and forks due to local-only
    // drafts and fills; rebase `ApplyUpdate::expected_revision` to the target
    // engine's revision while still running full preview/blocker/conflict checks.
    if let Operation::Update(update) = &mut operation {
        update.expected_revision = rev;
    }
    let res = engine.apply_hosted(rev, operation, evaluators);
    Arc::make_mut(&mut engine.document.project).clear_id_lease();

    if let Some((prev, prev_next_def)) = saved_drafts
        && res.is_err()
    {
        engine.document.drafts = prev;
        Arc::make_mut(&mut engine.document.project).next_definition_id = prev_next_def;
    }
    res.map(|_| ())
}

fn confirmed_package_part_file_model(engine: &Engine, package: DefinitionId) -> Option<ModelRef> {
    let draft = engine.document.drafts.get(package)?;
    let Definition::Package(pkg) = &draft.definition else {
        return None;
    };
    let PackageModel::PartFile(pf) = &pkg.model else {
        return None;
    };
    Some(pf.model)
}

fn extract_published_drafts(engine: &Engine, operation: &Operation) -> Option<Drafts> {
    let mut wanted: BTreeSet<DefinitionId> = BTreeSet::new();
    match operation {
        Operation::Library(LibraryCommand::Publish { drafts, .. })
        | Operation::Library(LibraryCommand::PublishWithParts { drafts, .. }) => {
            wanted.extend(drafts.iter().copied());
        }
        Operation::Library(LibraryCommand::ImportModel(req)) => {
            if let Some(assign) = &req.assign {
                wanted.insert(assign.package);
                for draft in &engine.drafts().items {
                    if let Definition::Footprint(f) = &draft.definition
                        && f.package.id == assign.package
                    {
                        wanted.insert(draft.id);
                    }
                }
            }
        }
        Operation::Library(LibraryCommand::PackArtwork { edits, .. }) => {
            wanted.extend(edits.iter().map(|e| e.id));
        }
        Operation::Library(LibraryCommand::PackageFromGenerator(req)) => {
            wanted.insert(req.draft);
            let mut binding_ids = BTreeSet::new();
            for draft in &engine.drafts().items {
                match &draft.definition {
                    Definition::Footprint(f) if f.package.id == req.draft => {
                        wanted.insert(draft.id);
                    }
                    Definition::Binding(b) if b.package.id == req.draft => {
                        wanted.insert(draft.id);
                        binding_ids.insert(draft.id);
                    }
                    _ => {}
                }
            }
            if !binding_ids.is_empty() {
                for draft in &engine.drafts().items {
                    if let Definition::Component(c) = &draft.definition
                        && c.implementations
                            .iter()
                            .any(|r| binding_ids.contains(&r.id))
                    {
                        wanted.insert(draft.id);
                    }
                }
            }
        }
        Operation::Library(LibraryCommand::DraftPart {
            component,
            datasheet: Some(sheet),
            ..
        }) if !sheet.ratings.is_empty() => {
            wanted.insert(*component);
        }
        _ => return None,
    }
    if wanted.is_empty() {
        return None;
    }
    let items: Vec<_> = engine
        .drafts()
        .items
        .iter()
        .filter(|d| wanted.contains(&d.id))
        .cloned()
        .collect();
    if items.is_empty() {
        return None;
    }
    Some(Drafts {
        items,
        ..Default::default()
    })
}

fn wire_end_to_target(end: WireEnd) -> WireTarget {
    match end {
        WireEnd::Terminal(endpoint) => WireTarget::Terminal(endpoint),
        WireEnd::Junction(j) => WireTarget::Junction(j),
        WireEnd::Label(l) => WireTarget::Label(l),
        WireEnd::SheetPin(sp) => WireTarget::SheetPin(sp),
        WireEnd::Free(free) => WireTarget::Free(free),
    }
}

/// Generate per-user compensating inverse domain commands from the state
/// immediately before (`before`) and after (`after`) applying `operation`.
fn compute_inverse(
    before: &Project,
    after: &Project,
    operation: &Operation,
    outcome: &Outcome,
) -> Option<Vec<Operation>> {
    match operation {
        Operation::Schematic(cmd) => compute_schematic_inverse(before, after, cmd, outcome),
        Operation::Instance(cmd) => compute_instance_inverse(before, cmd, outcome),
        Operation::Layout(cmd) => compute_layout_inverse(before, after, cmd, outcome),
        Operation::Block(cmd) => compute_block_inverse(before, cmd, outcome),
        _ => None,
    }
}

fn compute_schematic_inverse(
    before: &Project,
    after: &Project,
    cmd: &SchematicCommand,
    outcome: &Outcome,
) -> Option<Vec<Operation>> {
    let inv = match cmd {
        SchematicCommand::RenameProject { .. } => {
            vec![Operation::Schematic(SchematicCommand::RenameProject {
                name: before.name.clone(),
            })]
        }
        SchematicCommand::SetProperties { .. } => {
            vec![Operation::Schematic(SchematicCommand::SetProperties {
                properties: before.properties.clone(),
            })]
        }
        SchematicCommand::MoveUnit { occurrence, .. } => {
            let old = before.occurrence(*occurrence)?;
            vec![Operation::Schematic(SchematicCommand::MoveUnit {
                occurrence: *occurrence,
                position: old.position,
            })]
        }
        SchematicCommand::OrientUnit { occurrence, .. } => {
            let old = before.occurrence(*occurrence)?;
            vec![Operation::Schematic(SchematicCommand::OrientUnit {
                occurrence: *occurrence,
                rotation: old.rotation,
                mirror: old.mirror,
            })]
        }
        SchematicCommand::PlaceUnit { .. } => {
            let Outcome::UnitPlaced { occurrence } = outcome else {
                return None;
            };
            vec![Operation::Schematic(SchematicCommand::UnplaceUnit {
                occurrence: *occurrence,
            })]
        }
        SchematicCommand::UnplaceUnit { occurrence } => {
            let old = before.occurrence(*occurrence)?;
            vec![Operation::Schematic(SchematicCommand::PlaceUnit {
                instance: old.instance,
                unit: old.unit,
                position: old.position,
                sheet: Some(old.sheet),
            })]
        }
        SchematicCommand::PlaceLabel { .. } => {
            let Outcome::LabelPlaced { label } = outcome else {
                return None;
            };
            vec![Operation::Schematic(SchematicCommand::RemoveLabel {
                label: *label,
            })]
        }
        SchematicCommand::MoveLabel { label, .. } => {
            let old = before.label(*label)?;
            vec![Operation::Schematic(SchematicCommand::MoveLabel {
                label: *label,
                position: old.position,
            })]
        }
        SchematicCommand::EditLabel { label, .. } => {
            let old = before.label(*label)?;
            vec![Operation::Schematic(SchematicCommand::EditLabel {
                label: *label,
                name: Some(old.name.clone()),
                kind: Some(old.kind),
                rotation: Some(old.rotation),
            })]
        }
        SchematicCommand::RemoveLabel { label } => {
            let old = before.label(*label)?;
            vec![Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: Some(old.sheet),
                name: old.name.clone(),
                kind: old.kind,
                position: old.position,
                rotation: old.rotation,
                attach: None,
            })]
        }
        SchematicCommand::RenameNet { net, .. } => {
            let old = before.net(*net)?;
            vec![Operation::Schematic(SchematicCommand::RenameNet {
                net: *net,
                name: old.name.clone(),
            })]
        }
        SchematicCommand::AddSheet { .. } => {
            let Outcome::SheetAdded { sheet } = outcome else {
                return None;
            };
            vec![Operation::Schematic(SchematicCommand::DeleteSheet {
                sheet: *sheet,
            })]
        }
        SchematicCommand::RenameSheet { sheet, .. } => {
            let old = before.sheet(*sheet)?;
            vec![Operation::Schematic(SchematicCommand::RenameSheet {
                sheet: *sheet,
                name: old.name.clone(),
            })]
        }
        SchematicCommand::SetPage { sheet, .. } => {
            let old = before.sheet(*sheet)?;
            vec![Operation::Schematic(SchematicCommand::SetPage {
                sheet: *sheet,
                paper: old.paper,
                orientation: old.orientation,
            })]
        }
        SchematicCommand::PlaceJunction { .. } => {
            let Outcome::JunctionPlaced { junction } = outcome else {
                return None;
            };
            vec![Operation::Schematic(SchematicCommand::RemoveJunction {
                junction: *junction,
            })]
        }
        SchematicCommand::Connect { .. } | SchematicCommand::DrawWire { .. } => {
            let before_ids: BTreeSet<Id> = before.wires.iter().map(|w| w.id).collect();
            let added: Vec<Operation> = after
                .wires
                .iter()
                .filter(|w| !before_ids.contains(&w.id))
                .map(|w| Operation::Schematic(SchematicCommand::Disconnect { wire: w.id }))
                .collect();
            if added.is_empty() {
                return None;
            }
            added
        }
        SchematicCommand::Disconnect { wire } => {
            let old = before.wire(*wire)?;
            vec![Operation::Schematic(SchematicCommand::DrawWire {
                sheet: Some(old.sheet),
                from: wire_end_to_target(old.from),
                corners: old.corners.clone(),
                to: wire_end_to_target(old.to),
            })]
        }
        _ => return None,
    };
    Some(inv)
}

fn compute_instance_inverse(
    before: &Project,
    cmd: &InstanceCommand,
    outcome: &Outcome,
) -> Option<Vec<Operation>> {
    let inv = match cmd {
        InstanceCommand::Place(_) => {
            let Outcome::InstancePlaced { instance, .. } = outcome else {
                return None;
            };
            vec![Operation::Instance(InstanceCommand::Remove {
                instance: *instance,
            })]
        }
        InstanceCommand::SetDesignator { instance, .. } => {
            let old = before.instance(*instance)?;
            vec![Operation::Instance(InstanceCommand::SetDesignator {
                instance: *instance,
                designator: old.designator.clone(),
            })]
        }
        InstanceCommand::SetCompanion { instance, .. } => {
            let old = before.instance(*instance)?;
            vec![Operation::Instance(InstanceCommand::SetCompanion {
                instance: *instance,
                target: old.companion_of,
            })]
        }
        InstanceCommand::SetAlternates { instance, .. } => {
            let old = before.instance(*instance)?;
            vec![Operation::Instance(InstanceCommand::SetAlternates {
                instance: *instance,
                alternates: old.alternates.clone(),
            })]
        }
        InstanceCommand::SetNoConnect {
            instance,
            terminals,
            ..
        } => {
            let old = before.instance(*instance)?;
            let mut restore_true = Vec::new();
            let mut restore_false = Vec::new();
            for terminal in terminals {
                if old.no_connect.contains(terminal) {
                    restore_true.push(*terminal);
                } else {
                    restore_false.push(*terminal);
                }
            }
            let mut ops = Vec::new();
            if !restore_true.is_empty() {
                ops.push(Operation::Instance(InstanceCommand::SetNoConnect {
                    instance: *instance,
                    terminals: restore_true,
                    no_connect: true,
                }));
            }
            if !restore_false.is_empty() {
                ops.push(Operation::Instance(InstanceCommand::SetNoConnect {
                    instance: *instance,
                    terminals: restore_false,
                    no_connect: false,
                }));
            }
            if ops.is_empty() {
                return None;
            }
            ops
        }
        InstanceCommand::SetUnitUnused { instance, unit, .. } => {
            let old = before.instance(*instance)?;
            vec![Operation::Instance(InstanceCommand::SetUnitUnused {
                instance: *instance,
                unit: *unit,
                unused: old.unused_units.contains(unit),
            })]
        }
        InstanceCommand::SetPhysical { instance, .. } => {
            let old = before.instance(*instance)?;
            vec![Operation::Instance(InstanceCommand::SetPhysical {
                instance: *instance,
                choice: old.physical,
            })]
        }
        InstanceCommand::AssignPart { instances, .. } => {
            let mut by_part: BTreeMap<Option<crate::ids::PartRef>, Vec<Id>> = BTreeMap::new();
            for id in instances {
                let old = before.instance(*id)?;
                by_part.entry(old.part).or_default().push(*id);
            }
            by_part
                .into_iter()
                .map(|(part, ids)| {
                    Operation::Instance(InstanceCommand::AssignPart {
                        instances: ids,
                        part,
                    })
                })
                .collect()
        }
        _ => return None,
    };
    Some(inv)
}

fn compute_layout_inverse(
    before: &Project,
    after: &Project,
    cmd: &LayoutCommand,
    outcome: &Outcome,
) -> Option<Vec<Operation>> {
    let inv = match cmd {
        LayoutCommand::MoveParts {
            moves,
            copper: None,
        } => {
            let mut back = Vec::with_capacity(moves.len());
            for m in moves {
                let old = before.placement_of(m.instance)?;
                back.push(crate::layout::arrange::PartMove {
                    instance: m.instance,
                    position: old.position_mm(),
                    rotation_deg: old.rotation_deg(),
                    layer: old.layer,
                });
            }
            if back.is_empty() {
                return None;
            }
            vec![Operation::Layout(LayoutCommand::MoveParts {
                moves: back,
                copper: None,
            })]
        }
        LayoutCommand::LockObjects { objects, .. } => {
            let mut restore_locked = crate::layout::several::Objects::default();
            let mut restore_unlocked = crate::layout::several::Objects::default();
            for &id in &objects.parts {
                let old = before.placement_of(id)?;
                if old.locked {
                    restore_locked.parts.push(id);
                } else {
                    restore_unlocked.parts.push(id);
                }
            }
            for &id in &objects.tracks {
                let old = before.tracks.iter().find(|t| t.id == id)?;
                if old.locked {
                    restore_locked.tracks.push(id);
                } else {
                    restore_unlocked.tracks.push(id);
                }
            }
            for &id in &objects.vias {
                let old = before.via(id)?;
                if old.locked {
                    restore_locked.vias.push(id);
                } else {
                    restore_unlocked.vias.push(id);
                }
            }
            for &id in &objects.fills {
                let old = before.fills.iter().find(|f| f.id == id)?;
                if old.locked {
                    restore_locked.fills.push(id);
                } else {
                    restore_unlocked.fills.push(id);
                }
            }
            let has_any = |o: &crate::layout::several::Objects| {
                !o.parts.is_empty()
                    || !o.tracks.is_empty()
                    || !o.vias.is_empty()
                    || !o.fills.is_empty()
            };
            let mut ops = Vec::new();
            if has_any(&restore_locked) {
                ops.push(Operation::Layout(LayoutCommand::LockObjects {
                    objects: restore_locked,
                    locked: true,
                }));
            }
            if has_any(&restore_unlocked) {
                ops.push(Operation::Layout(LayoutCommand::LockObjects {
                    objects: restore_unlocked,
                    locked: false,
                }));
            }
            if ops.is_empty() {
                return None;
            }
            ops
        }
        LayoutCommand::SetFabrication(_) => {
            vec![Operation::Layout(LayoutCommand::SetFabrication(
                before.fabrication,
            ))]
        }
        LayoutCommand::AddVia { .. } => {
            let Outcome::ViaAdded { via } = outcome else {
                return None;
            };
            vec![Operation::Layout(LayoutCommand::DeleteObjects {
                objects: crate::layout::several::Objects {
                    vias: vec![*via],
                    ..Default::default()
                },
            })]
        }
        LayoutCommand::MoveVia { id, .. } => {
            let old = before.via(*id)?;
            vec![Operation::Layout(LayoutCommand::MoveVia {
                id: *id,
                position: old.position_mm(),
            })]
        }
        LayoutCommand::ViaEdit { ids, .. } => {
            let mut ops = Vec::with_capacity(ids.len());
            for &id in ids {
                let old = before.via(id)?;
                ops.push(Operation::Layout(LayoutCommand::ViaEdit {
                    ids: vec![id],
                    drill_nm: Some(old.drill_nm),
                    diameter_nm: Some(old.diameter_nm),
                    span: Some(old.span),
                    tenting: Some(old.tenting),
                    fill: Some(old.fill),
                    backdrill: Some(old.backdrill),
                }));
            }
            if ops.is_empty() {
                return None;
            }
            ops
        }
        LayoutCommand::Route { .. } => {
            let before_ids: BTreeSet<Id> = before.tracks.iter().map(|t| t.id).collect();
            let added: Vec<Id> = after
                .tracks
                .iter()
                .filter(|t| !before_ids.contains(&t.id))
                .map(|t| t.id)
                .collect();
            if added.is_empty() {
                return None;
            }
            vec![Operation::Layout(LayoutCommand::DeleteObjects {
                objects: crate::layout::several::Objects {
                    tracks: added,
                    ..Default::default()
                },
            })]
        }
        LayoutCommand::SetTrack { id, .. } => {
            let old = before.tracks.iter().find(|t| t.id == *id)?;
            vec![Operation::Layout(LayoutCommand::SetTrack {
                id: *id,
                width: Some(old.width_mm()),
                layer: Some(old.layer),
                teardrop: Some(old.teardrop),
            })]
        }
        _ => return None,
    };
    Some(inv)
}

fn compute_block_inverse(
    before: &Project,
    cmd: &BlockCommand,
    outcome: &Outcome,
) -> Option<Vec<Operation>> {
    let inv = match cmd {
        BlockCommand::Add { .. } => {
            let Outcome::BlockAdded { block } = outcome else {
                return None;
            };
            vec![Operation::Block(BlockCommand::Delete { ids: vec![*block] })]
        }
        BlockCommand::Rename { id, .. } => {
            let old = before.block(*id)?;
            vec![Operation::Block(BlockCommand::Rename {
                id: *id,
                name: old.name.clone(),
            })]
        }
        BlockCommand::BoardLock { ids, .. } => {
            let mut restore_locked = Vec::new();
            let mut restore_unlocked = Vec::new();
            for id in ids {
                let old = before.block(*id)?;
                if old.locked {
                    restore_locked.push(*id);
                } else {
                    restore_unlocked.push(*id);
                }
            }
            let mut ops = Vec::new();
            if !restore_locked.is_empty() {
                ops.push(Operation::Block(BlockCommand::BoardLock {
                    ids: restore_locked,
                    locked: true,
                }));
            }
            if !restore_unlocked.is_empty() {
                ops.push(Operation::Block(BlockCommand::BoardLock {
                    ids: restore_unlocked,
                    locked: false,
                }));
            }
            if ops.is_empty() {
                return None;
            }
            ops
        }
        BlockCommand::SetOutline { id, .. } => {
            let old = before.block(*id)?;
            vec![Operation::Block(BlockCommand::SetOutline {
                id: *id,
                outline: old.outline.clone(),
            })]
        }
        BlockCommand::SetSheetRegion { id, .. } => {
            let old = before.block(*id)?;
            vec![Operation::Block(BlockCommand::SetSheetRegion {
                id: *id,
                region: old.sheet_region.clone(),
            })]
        }
        BlockCommand::SetBlueprint { id, .. } => {
            let old = before.block(*id)?;
            vec![Operation::Block(BlockCommand::SetBlueprint {
                id: *id,
                blueprint: old.blueprint.clone(),
            })]
        }
        _ => return None,
    };
    Some(inv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{ComponentRef, DefinitionKind, Revision, UnitId};
    use crate::instances::NewInstance;
    use crate::library::{Definition, DefinitionMeta};
    use crate::model::{LabelKind, Layer};
    use crate::units::PointNm;

    fn demo_base() -> Result<(Engine, ContentHash)> {
        let engine = Engine::demo()?;
        let hash = canonical_project_sha256(engine.project())?;
        Ok((engine, hash))
    }

    #[test]
    fn local_project_without_lease_allocates_sequentially_and_never_persists_lease() -> Result<()> {
        let mut project = Project::default();
        assert_eq!(project.id_lease(), None);
        assert_eq!(project.allocate()?, 1);
        assert_eq!(project.allocate()?, 2);

        project.set_id_lease(Some(LocalIdLease::new(10_000, 10_003)));
        assert_eq!(project.allocate()?, 10_000);
        assert_eq!(project.allocate_net()?, 10_001);
        assert_eq!(project.allocate()?, 10_002);
        // Exhausted lease fails cleanly rather than colliding.
        assert!(project.allocate().is_err());

        // Lease is strictly transient and never written to JSON.
        let json = serde_json::to_string(&project)?;
        assert!(!json.contains("id_lease"));
        let roundtrip: Project = serde_json::from_str(&json)?;
        assert_eq!(roundtrip.id_lease(), None);
        assert_eq!(roundtrip.next_id, 10_003);
        Ok(())
    }

    #[test]
    fn disjoint_leases_rebase_and_converge_byte_identically() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let comp = base.project().instances[0].component;
        let sym = base.project().instances[0].representation;
        let phys = base.project().instances[0].physical;

        let mut a = CollabSession::new(
            "room-1",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-1",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );
        let mut viewer = CollabSession::new(
            "room-1",
            "sess-v",
            CollabRole::Viewer,
            base_hash,
            0,
            None,
            base.fork(),
        );

        // Viewer cannot mutate locally.
        let viewer_err = viewer.apply_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Blocked".into(),
            }),
            100,
        );
        assert_eq!(
            viewer_err.as_ref().err().and_then(Error::rule),
            Some("collab.read_only")
        );
        // Viewer can still query.
        assert!(viewer.query(Query::Bom {}).is_ok());

        // A and B concurrently create components + move layout parts.
        let place_a = a.apply_local(
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: ComponentRef::new(comp.id, Revision::FIRST),
                designator: Some("R10".into()),
                properties: Vec::new(),
                representation: Some(sym),
                unit: Some(UnitId(1)),
                position: Some(PointNm::from_mm_f64_rounded([30.0, 10.0])?),
                physical: phys,
            })),
            101,
        )?;
        let Outcome::InstancePlaced { instance: id_a, .. } = place_a.outcome else {
            return Err(Error::Invalid("expected InstancePlaced for A".into()));
        };
        assert!((10_000..11_000).contains(&id_a));

        let place_b = b.apply_local(
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: ComponentRef::new(comp.id, Revision::FIRST),
                designator: Some("R20".into()),
                properties: Vec::new(),
                representation: Some(sym),
                unit: Some(UnitId(1)),
                position: Some(PointNm::from_mm_f64_rounded([40.0, -10.0])?),
                physical: phys,
            })),
            102,
        )?;
        let Outcome::InstancePlaced { instance: id_b, .. } = place_b.outcome else {
            return Err(Error::Invalid("expected InstancePlaced for B".into()));
        };
        assert!((20_000..21_000).contains(&id_b));
        assert_ne!(id_a, id_b);

        // B queues a second local edit referencing its newly leased ID before seq 1 arrives.
        let move_b = b.apply_local(
            Operation::Layout(LayoutCommand::Place {
                instance: id_b,
                position: [30.0, 20.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }),
            103,
        )?;

        let mut env1 = place_a
            .broadcast
            .ok_or_else(|| Error::Invalid("missing envelope 1".into()))?;
        env1.seq = 1;
        let mut env2 = place_b
            .broadcast
            .ok_or_else(|| Error::Invalid("missing envelope 2".into()))?;
        env2.seq = 2;
        let mut env3 = move_b
            .broadcast
            .ok_or_else(|| Error::Invalid("missing envelope 3".into()))?;
        env3.seq = 3;

        for env in [&env1, &env2, &env3] {
            let ra = a.apply_remote(env.clone())?;
            let rb = b.apply_remote(env.clone())?;
            let rv = viewer.apply_remote(env.clone())?;
            assert!(ra.conflicts.is_empty());
            assert!(rb.conflicts.is_empty());
            assert!(rv.conflicts.is_empty());
        }

        assert_eq!(a.pending_count(), 0);
        assert_eq!(b.pending_count(), 0);
        let hash_a = a.canonical_project_sha256()?;
        let hash_b = b.canonical_project_sha256()?;
        let hash_v = viewer.canonical_project_sha256()?;
        assert_eq!(hash_a, hash_b);
        assert_eq!(hash_b, hash_v);
        assert_eq!(a.canonical_project_json()?, b.canonical_project_json()?);
        assert_eq!(
            b.canonical_project_json()?,
            viewer.canonical_project_json()?
        );
        Ok(())
    }

    #[test]
    fn per_user_compensating_undo_preserves_peer_edits() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let r1 = base.project().instances[0].id;
        let r2 = base.project().instances[1].id;

        let mut a = CollabSession::new(
            "room-u",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-u",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        // A moves R1; B moves R2 concurrently.
        let mut env1 = a
            .apply_local(
                Operation::Layout(LayoutCommand::MoveParts {
                    moves: vec![crate::layout::arrange::PartMove {
                        instance: r1,
                        position: [22.0, 12.0],
                        rotation_deg: 90.0,
                        layer: Layer::Top,
                    }],
                    copper: None,
                }),
                200,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected env1".into()))?;
        env1.seq = 1;

        let mut env2 = b
            .apply_local(
                Operation::Layout(LayoutCommand::MoveParts {
                    moves: vec![crate::layout::arrange::PartMove {
                        instance: r2,
                        position: [34.0, 18.0],
                        rotation_deg: 180.0,
                        layer: Layer::Top,
                    }],
                    copper: None,
                }),
                201,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected env2".into()))?;
        env2.seq = 2;

        for env in [&env1, &env2] {
            a.apply_remote(env.clone())?;
            b.apply_remote(env.clone())?;
        }

        // Editor A triggers per-user undo: R1 returns to [8.0, 8.0], R2 stays at [34.0, 18.0]!
        let undo_envs = a.undo_local(202)?;
        assert_eq!(undo_envs.len(), 1);
        let mut env3 = undo_envs[0].clone();
        env3.seq = 3;
        a.apply_remote(env3.clone())?;
        b.apply_remote(env3)?;

        let p_a_r1 = a
            .project()
            .placement_of(r1)
            .ok_or_else(|| Error::NotFound("R1 missing".into()))?;
        let p_a_r2 = a
            .project()
            .placement_of(r2)
            .ok_or_else(|| Error::NotFound("R2 missing".into()))?;
        assert_eq!(p_a_r1.position_mm(), [8.0, 8.0]);
        assert_eq!(p_a_r1.rotation_deg(), 0.0);
        assert_eq!(p_a_r2.position_mm(), [34.0, 18.0]);
        assert_eq!(p_a_r2.rotation_deg(), 180.0);
        assert_eq!(a.canonical_project_sha256()?, b.canonical_project_sha256()?);
        Ok(())
    }

    #[test]
    fn private_drafts_stay_local_until_publish_and_conflicts_mark_cleanly() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let mut a = CollabSession::new(
            "room-d",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-d",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        // Private draft stays strictly local (no broadcast envelope).
        let draft_res = a.apply_local(
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Private Draft".into(),
                    ..Default::default()
                },
                definition: Definition::empty(DefinitionKind::Component),
            }),
            300,
        )?;
        assert!(draft_res.broadcast.is_none());
        assert_eq!(a.pending_count(), 0);
        assert!(
            a.engine()
                .drafts()
                .items
                .iter()
                .any(|d| d.meta.name == "Private Draft")
        );

        // Un-rebaseable conflict: A and B both place a label, then A removes it,
        // while B tries to edit the removed label before receiving A's remove.
        let label_res = a.apply_local(
            Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: None,
                name: "CLK".into(),
                kind: LabelKind::Local,
                position: PointNm::from_mm_f64_rounded([0.0, 20.0])?,
                rotation: Default::default(),
                attach: None,
            }),
            301,
        )?;
        let Outcome::LabelPlaced { label } = label_res.outcome else {
            return Err(Error::Invalid("expected LabelPlaced".into()));
        };
        let mut env1 = label_res
            .broadcast
            .ok_or_else(|| Error::Invalid("expected label env".into()))?;
        env1.seq = 1;
        a.apply_remote(env1.clone())?;
        b.apply_remote(env1)?;

        // A removes the label; B speculatively moves it before seeing the removal.
        let mut rm_env = a
            .apply_local(
                Operation::Schematic(SchematicCommand::RemoveLabel { label }),
                302,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected remove env".into()))?;
        rm_env.seq = 2;

        let _move_env = b.apply_local(
            Operation::Schematic(SchematicCommand::MoveLabel {
                label,
                position: PointNm::from_mm_f64_rounded([5.0, 25.0])?,
            }),
            303,
        )?;
        assert_eq!(b.pending_count(), 1);

        // When A's RemoveLabel arrives at B, B's MoveLabel conflicts cleanly and is dropped.
        let report = b.apply_remote(rm_env)?;
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].command, "label.move");
        assert_eq!(b.pending_count(), 0);
        assert!(b.project().label(label).is_none());
        // A's private draft is still intact on A even after remote rebase.
        assert!(
            a.engine()
                .drafts()
                .items
                .iter()
                .any(|d| d.meta.name == "Private Draft")
        );
        Ok(())
    }

    #[test]
    fn apply_remote_rejects_seq_zero_gaps_and_base_revision_mismatch_with_resync() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let mut a = CollabSession::new(
            "room-seq",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-seq",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        let env1_raw = a
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Step 1".into(),
                }),
                400,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env1".into()))?;
        let env2_raw = a
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Step 2".into(),
                }),
                401,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env2".into()))?;
        let env3_raw = a
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Step 3".into(),
                }),
                402,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env3".into()))?;

        // 1. Unsequenced envelope (seq == 0) is rejected with COLLAB_RESYNC_REQUIRED without mutating state.
        let before_b_sha = b.canonical_project_sha256()?;
        let seq_zero_err = b.apply_remote(env1_raw.clone());
        assert_eq!(
            seq_zero_err.as_ref().err().and_then(Error::rule),
            Some(codes::COLLAB_RESYNC_REQUIRED)
        );
        assert_eq!(b.last_server_seq(), 0);
        assert_eq!(b.canonical_project_sha256()?, before_b_sha);

        // 2. Apply contiguous seq 1 cleanly.
        let mut env1 = env1_raw;
        env1.seq = 1;
        let rep1 = b.apply_remote(env1.clone())?;
        assert!(!rep1.duplicate);
        assert_eq!(b.last_server_seq(), 1);
        assert_eq!(b.project().name, "Step 1");

        // 3. Valid duplicate (seq <= last_server_seq with matching base_revision) is idempotently ignored.
        let dup_rep = b.apply_remote(env1.clone())?;
        assert!(dup_rep.duplicate);
        assert_eq!(dup_rep.server_seq, 1);
        assert_eq!(b.project().name, "Step 1");

        // 4. Sequence gap (expected seq 2, got seq 3) is rejected with COLLAB_RESYNC_REQUIRED without mutating state.
        let mut env3 = env3_raw;
        env3.seq = 3;
        let gap_err = b.apply_remote(env3);
        assert_eq!(
            gap_err.as_ref().err().and_then(Error::rule),
            Some(codes::COLLAB_RESYNC_REQUIRED)
        );
        assert_eq!(b.last_server_seq(), 1);
        assert_eq!(b.project().name, "Step 1");

        // 5. Base revision mismatch (both on next seq AND on duplicate seq) is rejected with COLLAB_RESYNC_REQUIRED.
        let wrong_base = bytes_hash(b"diverged-base-revision");
        let mut bad_base_next = env2_raw.clone();
        bad_base_next.seq = 2;
        bad_base_next.base_revision = wrong_base;
        let bad_base_err = b.apply_remote(bad_base_next);
        assert_eq!(
            bad_base_err.as_ref().err().and_then(Error::rule),
            Some(codes::COLLAB_RESYNC_REQUIRED)
        );
        assert_eq!(b.last_server_seq(), 1);
        assert_eq!(b.project().name, "Step 1");

        let mut bad_base_dup = env1;
        bad_base_dup.base_revision = wrong_base;
        let bad_dup_err = b.apply_remote(bad_base_dup);
        assert_eq!(
            bad_dup_err.as_ref().err().and_then(Error::rule),
            Some(codes::COLLAB_RESYNC_REQUIRED)
        );
        assert_eq!(b.last_server_seq(), 1);

        // 6. Contiguous valid seq 2 still succeeds cleanly afterwards.
        let mut env2 = env2_raw;
        env2.seq = 2;
        let rep2 = b.apply_remote(env2)?;
        assert!(!rep2.duplicate);
        assert_eq!(b.last_server_seq(), 2);
        assert_eq!(b.project().name, "Step 2");
        Ok(())
    }

    #[test]
    fn import_model_and_pack_artwork_survive_remote_rebase_and_publish_on_peers() -> Result<()> {
        use crate::library::bundle::{AssetBytes, PackedAsset, asset_hash};
        use crate::library::marking::{ARTWORK_MEDIA_TYPE, Anchor, MarkingItem, MarkingSpec};
        use crate::library::model3d::{AssignModel, ImportModel};
        use crate::library::{DraftEdit, PackageDefinition};
        use crate::units::Nm;

        let (base, base_hash) = demo_base()?;
        let comp_ref = base.project().instances[0].component;

        let mut a = CollabSession::new(
            "room-assets",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-assets",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        // Editor A drafts a local package + drafts existing component.
        let pkg_draft_out = a.apply_local(
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Custom Pkg".into(),
                    ..Default::default()
                },
                definition: Definition::Package(PackageDefinition::default()),
            }),
            500,
        )?;
        assert!(pkg_draft_out.broadcast.is_none());
        let Outcome::DraftCreated { id: pkg_draft_id } = pkg_draft_out.outcome else {
            return Err(Error::Invalid("expected DraftCreated for package".into()));
        };

        // `Engine::demo()` keeps Resistor's component draft open (`close: false`);
        // draft it only if absent.
        let comp_draft_id = comp_ref.id;
        if a.engine().drafts().get(comp_draft_id).is_none() {
            let comp_draft_out = a.apply_local(
                Operation::Library(LibraryCommand::DraftFrom {
                    revision: comp_ref.erased(),
                }),
                501,
            )?;
            assert!(comp_draft_out.broadcast.is_none());
        }

        // 1. ImportModel (with assign to local package draft) MUST NOT be local-only!
        let step_bytes = b"ISO-10303-21; /* collab model */ END-ISO-10303-21;".to_vec();
        let step_asset = PackedAsset {
            hash: asset_hash(&step_bytes),
            media_type: "model/step".into(),
            data: AssetBytes::new(step_bytes),
        };
        let model_def = crate::library::model3d::tests::model(&step_asset);
        let import_op = Operation::Library(LibraryCommand::ImportModel(Box::new(ImportModel {
            name: "Collab 3D Body".into(),
            assets: vec![step_asset.clone()],
            definition: Box::new(model_def),
            assign: Some(AssignModel {
                package: pkg_draft_id,
                lead_map: Vec::new(),
                part: None,
            }),
        })));
        assert!(!is_local_only_operation(&import_op));
        let import_res = a.apply_local(import_op, 502)?;
        let Outcome::DraftCreated { id: model_draft_id } = import_res.outcome else {
            return Err(Error::Invalid("expected DraftCreated for model".into()));
        };
        let mut env_import = import_res
            .broadcast
            .ok_or_else(|| Error::Invalid("ImportModel must broadcast".into()))?;

        // 2. PackArtwork MUST NOT be local-only!
        let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><rect width=\"10\" height=\"10\"/></svg>".to_vec();
        let svg_asset = PackedAsset {
            hash: asset_hash(&svg_bytes),
            media_type: ARTWORK_MEDIA_TYPE.into(),
            data: AssetBytes::new(svg_bytes),
        };
        let comp_draft = a
            .engine()
            .drafts()
            .get(comp_draft_id)
            .ok_or_else(|| Error::NotFound("comp draft missing".into()))?;
        let mut comp_def = comp_draft.definition.clone();
        if let Definition::Component(ref mut c) = comp_def {
            c.marking = Some(Box::new(MarkingSpec {
                items: vec![MarkingItem::Artwork {
                    svg: svg_asset.hash,
                    size_nm: [Nm::new(1_000_000)?, Nm::new(1_000_000)?],
                    anchor: Anchor::Centre,
                    licence: Some("CC0-1.0".into()),
                }],
                ..Default::default()
            }));
        }
        let pack_op = Operation::Library(LibraryCommand::PackArtwork {
            edits: vec![DraftEdit {
                id: comp_draft_id,
                meta: comp_draft.meta.clone(),
                definition: comp_def,
            }],
            artwork: vec![svg_asset.clone()],
        });
        assert!(!is_local_only_operation(&pack_op));
        let mut env_artwork = a
            .apply_local(pack_op, 503)?
            .broadcast
            .ok_or_else(|| Error::Invalid("PackArtwork must broadcast".into()))?;

        // 3. Peer B commits a concurrent edit BEFORE A's ImportModel / PackArtwork confirm.
        //    Rebasing A's pending ops onto B's remote edit MUST NOT wipe either asset or duplicate A's drafts!
        let mut env_peer = b
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Peer Concurrent Edit".into(),
                }),
                504,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing peer env".into()))?;
        env_peer.seq = 1;
        let rep_a_peer = a.apply_remote(env_peer.clone())?;
        assert!(rep_a_peer.conflicts.is_empty());
        b.apply_remote(env_peer)?;

        assert!(
            a.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == step_asset.hash),
            "ImportModel asset must survive pending rebase"
        );
        assert!(
            a.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == svg_asset.hash),
            "PackArtwork asset must survive pending rebase"
        );
        assert_eq!(
            a.engine()
                .drafts()
                .items
                .iter()
                .filter(|d| d.meta.name == "Collab 3D Body")
                .count(),
            1,
            "pending ImportModel rebase must not duplicate model draft"
        );

        // 4. Confirm ImportModel (seq 2) and PackArtwork (seq 3) on both A and B.
        env_import.seq = 2;
        env_artwork.seq = 3;
        for env in [&env_import, &env_artwork] {
            let ra = a.apply_remote(env.clone())?;
            let rb = b.apply_remote(env.clone())?;
            assert!(ra.conflicts.is_empty(), "A conflicts: {:?}", ra.conflicts);
            assert!(rb.conflicts.is_empty(), "B conflicts: {:?}", rb.conflicts);
        }
        assert!(
            b.confirmed()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == step_asset.hash),
            "Peer B must hold ImportModel packed 3D asset"
        );
        assert!(
            b.confirmed()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == svg_asset.hash),
            "Peer B must hold PackArtwork packed SVG asset"
        );
        assert_eq!(a.confirmed_project_sha256()?, b.confirmed_project_sha256()?);

        // 5. Editor A publishes the model draft & component draft with SVG artwork;
        //    both A and B MUST apply Publish cleanly without missing-asset failures!
        let mut env_publish = a
            .apply_local(
                Operation::Library(LibraryCommand::Publish {
                    drafts: vec![model_draft_id, comp_draft_id],
                    close: true,
                }),
                505,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("Publish must broadcast".into()))?;
        env_publish.seq = 4;
        let ra_pub = a.apply_remote(env_publish.clone())?;
        let rb_pub = b.apply_remote(env_publish)?;
        assert!(
            ra_pub.conflicts.is_empty(),
            "A publish conflicts: {:?}",
            ra_pub.conflicts
        );
        assert!(
            rb_pub.conflicts.is_empty(),
            "B publish conflicts: {:?}",
            rb_pub.conflicts
        );
        assert!(
            b.project()
                .library
                .models
                .iter()
                .any(|m| m.id == model_draft_id)
        );
        assert!(
            b.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == step_asset.hash)
        );
        assert!(
            b.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == svg_asset.hash)
        );
        assert_eq!(a.confirmed_project_sha256()?, b.confirmed_project_sha256()?);
        Ok(())
    }

    #[test]
    fn package_from_generator_survives_remote_rebase_and_converges_on_peers() -> Result<()> {
        use crate::commands::{Generate, GeneratedModel, ModuleSource, PackageFromGenerator};
        use crate::library::PackageDefinition;
        use crate::library::bundle::{AssetBytes, asset_hash};
        use crate::library::generated::{GeneratorParams, GeneratorRuntime, GeneratorScope};
        use crate::library::model3d::{AssetRef, ModelDefinition, ModelFormat, ModelProvenance};
        use crate::library::package_model::{PartDerived, PartValue};
        use crate::units::Nm;
        use sparksmith_generator_abi::v1::{
            ABI, Capability, Description, Effect, Footprint, GENERATE_PART, Generation, Graphic,
            Model, Opening, Package, PackageGeometry, Pad, PadShape, Param, ParamType, ParamValue,
            PartOffer, Primitive, Request, Scope, Side,
        };
        use sparksmith_generator_abi::{Failure, Generated};

        const GEN_MOD: &[u8] = b"collab-test-gen-wasm";
        const GEN_PART: &[u8] = b"collab-test-part-solidcraft";

        struct TestGenRuntime;
        impl GeneratorRuntime for TestGenRuntime {
            fn describe(&self, _module: &[u8]) -> std::result::Result<Description, Failure> {
                Ok(Description {
                    abi: ABI,
                    id: "collab-gen".into(),
                    version: 1,
                    title: "Collab Gen".into(),
                    licence: "MIT".into(),
                    deterministic: true,
                    capabilities: vec![Capability {
                        name: GENERATE_PART.into(),
                        effect: Effect::None,
                        title: None,
                        params: vec![Param {
                            key: "length".into(),
                            label: "Length".into(),
                            help: None,
                            ty: ParamType::Length {
                                min_nm: 500_000,
                                max_nm: 10_000_000,
                                step_nm: None,
                            },
                            default: ParamValue::Int(2_000_000),
                            group: None,
                            context: None,
                            ..Param::BLANK
                        }],
                        rules: Vec::new(),
                        presets: Vec::new(),
                        part: Some(PartOffer {
                            families: vec!["chip".into()],
                            scopes: vec![Scope::Package],
                            grammar: Vec::new(),
                            instance_fields: Vec::new(),
                        }),
                    }],
                    needs: Vec::new(),
                })
            }

            fn generate(
                &self,
                _module: &[u8],
                request: &Request,
            ) -> std::result::Result<Generated, Failure> {
                let length = match request.params.get("length") {
                    Some(ParamValue::Int(v)) => *v,
                    _ => return Err(Failure::one("param.missing", "length".into())),
                };
                let x = length / 2 - 350_000;
                let pad = |key: &str, at: [i64; 2]| Pad {
                    key: key.into(),
                    terminal: key.into(),
                    at,
                    rot_mdeg: 0,
                    shape: PadShape::Rect {
                        size: [600_000, 800_000],
                    },
                    side: Side::Top,
                    hole: None,
                    mask: Opening::Default,
                    paste: Opening::Default,
                    number: None,
                    kind: None,
                };
                let generation = Generation {
                    orderable: Vec::new(),
                    marking: None,
                    component: None,
                    symbol: None,
                    package: Package {
                        ports: Vec::new(),
                        terminals: vec!["1".into(), "2".into()],
                        geometry: PackageGeometry {
                            envelope_nm: [length, 800_000, 450_000],
                            max_envelope_nm: None,
                            seating_nm: 0,
                            leads: Vec::new(),
                            pin1: "1".into(),
                        },
                    },
                    footprint: Footprint {
                        bridges: Vec::new(),
                        pads: vec![pad("1", [-x, 0]), pad("2", [x, 0])],
                        courtyard: vec![
                            [-length / 2, -600_000],
                            [length / 2, -600_000],
                            [length / 2, 600_000],
                            [-length / 2, 600_000],
                        ],
                        silk: Vec::new(),
                        assembly: vec![Graphic {
                            key: "assembly".into(),
                            shape: Primitive::Rect {
                                min: [-length / 2, -400_000],
                                max: [length / 2, 400_000],
                            },
                            stroke_nm: 120_000,
                            fill: sparksmith_generator_abi::v1::Fill::None,
                        }],
                        keepouts: Vec::new(),
                    },
                    binding: Vec::new(),
                    model: Some(Model::PartFile {
                        asset: asset_hash(GEN_PART).to_string(),
                        values: [("length".to_string(), ParamValue::Int(length))]
                            .into_iter()
                            .collect(),
                    }),
                    fields: Vec::new(),
                    notes: Vec::new(),
                };
                let canonical = sparksmith_generator_abi::encode(&generation)
                    .map_err(|e| Failure::one("generator.invalid_output", e.to_string()))?;
                Ok(Generated {
                    result_hash: sparksmith_generator_abi::result_hash(&canonical),
                    canonical,
                    generation,
                    fuel_used: None,
                })
            }
        }

        let (mut base, base_hash) = demo_base()?;
        base.set_generators(Arc::new(TestGenRuntime));

        let mut a = CollabSession::new(
            "room-gen",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-gen",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        let pkg_out = a.apply_local(
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Working Pkg".into(),
                    ..Default::default()
                },
                definition: Definition::Package(PackageDefinition::default()),
            }),
            600,
        )?;
        let Outcome::DraftCreated { id: pkg_draft } = pkg_out.outcome else {
            return Err(Error::Invalid("expected package draft".into()));
        };

        let length = 2_000_000;
        let bounds = [
            [Nm::new(-length / 2)?, Nm::new(-400_000)?, Nm::new(0)?],
            [Nm::new(length / 2)?, Nm::new(400_000)?, Nm::new(450_000)?],
        ];
        let mut params = GeneratorParams::new();
        params.insert(
            "length".into(),
            crate::library::generated::ParamValue::Int(length),
        );
        let gen_op = Operation::Library(LibraryCommand::PackageFromGenerator(Box::new(
            PackageFromGenerator {
                draft: pkg_draft,
                generate: Generate {
                    module: ModuleSource {
                        hash: asset_hash(GEN_MOD),
                        data: Some(AssetBytes::new(GEN_MOD.to_vec())),
                    },
                    scope: GeneratorScope::Package,
                    params,
                    name: None,
                    replaces: None,
                    model: Some(GeneratedModel {
                        definition: ModelDefinition {
                            asset: AssetRef {
                                hash: asset_hash(GEN_PART),
                                bytes: GEN_PART.len() as u64,
                                media_type: ModelFormat::Solidcraft.media_type().into(),
                                file_name: "collab-gen.solidcraft".into(),
                            },
                            format: ModelFormat::Solidcraft,
                            bounds_nm: bounds,
                            provenance: ModelProvenance {
                                record: crate::library::Provenance {
                                    licence: Some("MIT".into()),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            ..ModelDefinition::default()
                        },
                        name: "Collab Gen Part".into(),
                        data: Some(AssetBytes::new(GEN_PART.to_vec())),
                        values: [("length".to_string(), PartValue::Nm(length))]
                            .into_iter()
                            .collect(),
                        derived: PartDerived {
                            bounds_nm: bounds,
                            bodies: 1,
                            ..PartDerived::default()
                        },
                    }),
                    bundle: None,
                    preset: None,
                },
                replace: true,
                terminals: Default::default(),
                renumber: Vec::new(),
            },
        )));
        assert!(!is_local_only_operation(&gen_op));

        let mut env_gen = a
            .apply_local(gen_op, 601)?
            .broadcast
            .ok_or_else(|| Error::Invalid("PackageFromGenerator must broadcast".into()))?;

        // Concurrent peer edit arrives BEFORE PackageFromGenerator confirms:
        // rebase MUST preserve both the WASM generator module and part-file assets!
        let mut env_peer = b
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Peer Before Gen".into(),
                }),
                602,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing peer env".into()))?;
        env_peer.seq = 1;
        let ra1 = a.apply_remote(env_peer.clone())?;
        assert!(
            ra1.conflicts.is_empty(),
            "A rebase conflicts: {:?}",
            ra1.conflicts
        );
        b.apply_remote(env_peer)?;

        assert!(
            a.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == asset_hash(GEN_MOD)),
            "generator WASM module asset must survive pending rebase"
        );
        assert!(
            a.project()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == asset_hash(GEN_PART)),
            "generator model asset must survive pending rebase"
        );

        // Confirm PackageFromGenerator as seq 2 on both A and B.
        env_gen.seq = 2;
        let ra2 = a.apply_remote(env_gen.clone())?;
        let rb2 = b.apply_remote(env_gen)?;
        assert!(
            ra2.conflicts.is_empty(),
            "A gen conflicts: {:?}",
            ra2.conflicts
        );
        assert!(
            rb2.conflicts.is_empty(),
            "B gen conflicts: {:?}",
            rb2.conflicts
        );
        assert!(
            b.confirmed()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == asset_hash(GEN_MOD))
        );
        assert!(
            b.confirmed()
                .library
                .assets
                .iter()
                .any(|asset| asset.hash == asset_hash(GEN_PART))
        );
        assert_eq!(a.confirmed_project_sha256()?, b.confirmed_project_sha256()?);
        Ok(())
    }

    #[test]
    fn apply_update_replays_cleanly_after_local_drafts_and_concurrent_peer_edits() -> Result<()> {
        use crate::updates::{ApplyUpdate, Change, Resolutions};

        let (base, base_hash) = demo_base()?;
        let r1 = base.project().instances[0].id;
        let comp_ref = base.project().instances[0].component;

        let mut a = CollabSession::new(
            "room-upd",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-upd",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        // Editor A performs several local-only draft ops so `a.view.revision()`
        // advances well ahead of `a.confirmed.revision()` and `b.confirmed.revision()`.
        for idx in 0..3 {
            let res = a.apply_local(
                Operation::Library(LibraryCommand::NewDraft {
                    meta: DefinitionMeta {
                        name: format!("Local Draft {idx}"),
                        ..Default::default()
                    },
                    definition: Definition::empty(DefinitionKind::Component),
                }),
                700 + idx,
            )?;
            assert!(res.broadcast.is_none());
        }
        assert!(a.engine().revision() > a.confirmed.revision());

        // Editor A publishes a new revision of R1's component (`Engine::demo()`
        // keeps Resistor's draft open with `close: false`).
        if a.engine().drafts().get(comp_ref.id).is_none() {
            let draft_out = a.apply_local(
                Operation::Library(LibraryCommand::DraftFrom {
                    revision: comp_ref.erased(),
                }),
                710,
            )?;
            assert!(draft_out.broadcast.is_none());
        }
        let mut env_pub = a
            .apply_local(
                Operation::Library(LibraryCommand::Publish {
                    drafts: vec![comp_ref.id],
                    close: true,
                }),
                711,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected publish env".into()))?;
        env_pub.seq = 1;
        a.apply_remote(env_pub.clone())?;
        b.apply_remote(env_pub)?;

        let new_comp_rev = a
            .project()
            .library
            .latest(comp_ref.id)
            .map(|(_, rev)| rev)
            .ok_or_else(|| Error::NotFound("published component missing".into()))?;
        assert!(new_comp_rev > comp_ref.revision);

        // Make one more local draft op on A so `a.view.revision()` != `a.confirmed.revision()`.
        a.apply_local(
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Extra Draft".into(),
                    ..Default::default()
                },
                definition: Definition::empty(DefinitionKind::Component),
            }),
            712,
        )?;
        let view_rev = a.engine().revision();
        assert_ne!(view_rev, a.confirmed.revision());

        // Genuinely stale `ApplyUpdate` passed to `apply_local` MUST still be rejected as Stale.
        let stale_err = a.apply_local(
            Operation::Update(Box::new(ApplyUpdate {
                expected_revision: 0,
                change: Change::ComponentRevision {
                    instances: vec![r1],
                    target: ComponentRef::new(comp_ref.id, new_comp_rev),
                    resolutions: Resolutions::default(),
                },
                remove_conflicting_tracks: false,
                merge_named_nets: false,
            })),
            713,
        );
        assert!(matches!(stale_err, Err(Error::Stale { .. })));

        // Valid `ApplyUpdate` built at `a.engine().revision()` succeeds locally.
        let mut env_update = a
            .apply_local(
                Operation::Update(Box::new(ApplyUpdate {
                    expected_revision: view_rev,
                    change: Change::ComponentRevision {
                        instances: vec![r1],
                        target: ComponentRef::new(comp_ref.id, new_comp_rev),
                        resolutions: Resolutions::default(),
                    },
                    remove_conflicting_tracks: false,
                    merge_named_nets: false,
                })),
                714,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected update env".into()))?;

        // Concurrent peer op arrives first (seq 2) -> A must rebase pending ApplyUpdate without Error::Stale!
        let mut env_peer = b
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Concurrent Rename".into(),
                }),
                715,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("expected peer env".into()))?;
        env_peer.seq = 2;
        let ra_peer = a.apply_remote(env_peer.clone())?;
        assert!(
            ra_peer.conflicts.is_empty(),
            "pending ApplyUpdate rebase failed: {:?}",
            ra_peer.conflicts
        );
        b.apply_remote(env_peer)?;

        // Confirm ApplyUpdate as seq 3 on BOTH author A (echo) and peer B -> zero conflicts, byte-identical!
        env_update.seq = 3;
        let ra_upd = a.apply_remote(env_update.clone())?;
        let rb_upd = b.apply_remote(env_update)?;
        assert!(
            ra_upd.conflicts.is_empty(),
            "A echo ApplyUpdate failed: {:?}",
            ra_upd.conflicts
        );
        assert!(
            rb_upd.conflicts.is_empty(),
            "B peer ApplyUpdate failed: {:?}",
            rb_upd.conflicts
        );
        assert!(ra_upd.acknowledged_local);
        assert_eq!(
            a.confirmed().instance(r1).map(|i| i.component.revision),
            Some(new_comp_rev)
        );
        assert_eq!(
            b.confirmed().instance(r1).map(|i| i.component.revision),
            Some(new_comp_rev)
        );
        assert_eq!(a.confirmed_project_sha256()?, b.confirmed_project_sha256()?);
        Ok(())
    }

    #[test]
    fn multi_op_undo_and_redo_roll_back_atomically_on_mid_loop_failure() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let r1 = base.project().instances[0].id;
        let r2 = base.project().instances[1].id;

        let mut a = CollabSession::new(
            "room-atomic",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );
        let mut b = CollabSession::new(
            "room-atomic",
            "sess-b",
            CollabRole::Editor,
            base_hash,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base.fork(),
        );

        // Lock R1 first (seq 1) so R1=locked and R2=unlocked.
        let mut env1 = a
            .apply_local(
                Operation::Layout(LayoutCommand::LockObjects {
                    objects: crate::layout::several::Objects {
                        parts: vec![r1],
                        ..Default::default()
                    },
                    locked: true,
                }),
                800,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env1".into()))?;
        env1.seq = 1;
        a.apply_remote(env1.clone())?;
        b.apply_remote(env1)?;

        // Unlock BOTH R1 and R2 in one op (seq 2): its inverse has TWO ops:
        // op 1: LockObjects { parts: [r1], locked: true }
        // op 2: LockObjects { parts: [r2], locked: false }
        let mut env2 = a
            .apply_local(
                Operation::Layout(LayoutCommand::LockObjects {
                    objects: crate::layout::several::Objects {
                        parts: vec![r1, r2],
                        ..Default::default()
                    },
                    locked: false,
                }),
                801,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env2".into()))?;
        env2.seq = 2;
        a.apply_remote(env2.clone())?;
        b.apply_remote(env2)?;

        // Peer B removes R2 (seq 3), so op 1 (on R1) would succeed while op 2 (on R2) MUST fail!
        let mut env3 = b
            .apply_local(
                Operation::Update(Box::new(crate::updates::ApplyUpdate {
                    expected_revision: b.engine().revision(),
                    change: crate::updates::Change::Instance {
                        edit: crate::updates::InstanceChange::Remove { instance: r2 },
                    },
                    remove_conflicting_tracks: true,
                    merge_named_nets: false,
                })),
                802,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing env3".into()))?;
        env3.seq = 3;
        a.apply_remote(env3.clone())?;
        b.apply_remote(env3)?;

        let pre_undo_sha = a.canonical_project_sha256()?;
        let pre_undo_pending = a.pending_count();
        let pre_undo_lease = a.id_lease();
        let pre_undo_seq = a.next_client_op_seq;
        let r1_locked_before_undo = a
            .project()
            .placement_of(r1)
            .ok_or_else(|| Error::NotFound("R1 missing".into()))?
            .locked;
        assert!(!r1_locked_before_undo);

        // Multi-op undo fails on op 2 -> MUST roll back op 1 atomically!
        assert!(a.undo_local(803).is_err());
        assert_eq!(a.canonical_project_sha256()?, pre_undo_sha);
        assert_eq!(a.pending_count(), pre_undo_pending);
        assert_eq!(a.id_lease(), pre_undo_lease);
        assert_eq!(a.next_client_op_seq, pre_undo_seq);
        assert_eq!(
            a.project()
                .placement_of(r1)
                .ok_or_else(|| Error::NotFound("R1 missing".into()))?
                .locked,
            r1_locked_before_undo,
            "first op of failed multi-op undo must be rolled back"
        );
        assert!(a.can_undo(), "failed undo entry must remain on undo stack");

        // Now test atomic rollback on multi-op REDO too!
        let (base2, base_hash2) = demo_base()?;
        let r1 = base2.project().instances[0].id;
        let r2 = base2.project().instances[1].id;
        let mut a2 = CollabSession::new(
            "room-atomic-redo",
            "sess-a",
            CollabRole::Owner,
            base_hash2,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base2.fork(),
        );
        let mut b2 = CollabSession::new(
            "room-atomic-redo",
            "sess-b",
            CollabRole::Editor,
            base_hash2,
            0,
            Some(IdLease {
                start: 20_000,
                end: 21_000,
            }),
            base2.fork(),
        );
        // Lock R1 (seq 1), then lock R1+R2 (seq 2), then undo:
        // - inverse[0] = LockObjects([r1], true)  -> inv_back = LockObjects([r1], true)
        // - inverse[1] = LockObjects([r2], false) -> inv_back = LockObjects([r2], true)
        // Reversed redo forward = [LockObjects([r2], true), LockObjects([r1], true)].
        // So removing R1 makes forward[0] visibly mutate R2 before forward[1] fails!
        let mut e1 = a2
            .apply_local(
                Operation::Layout(LayoutCommand::LockObjects {
                    objects: crate::layout::several::Objects {
                        parts: vec![r1],
                        ..Default::default()
                    },
                    locked: true,
                }),
                810,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing e1".into()))?;
        e1.seq = 1;
        a2.apply_remote(e1.clone())?;
        b2.apply_remote(e1)?;

        let mut e2 = a2
            .apply_local(
                Operation::Layout(LayoutCommand::LockObjects {
                    objects: crate::layout::several::Objects {
                        parts: vec![r1, r2],
                        ..Default::default()
                    },
                    locked: true,
                }),
                811,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing e2".into()))?;
        e2.seq = 2;
        a2.apply_remote(e2.clone())?;
        b2.apply_remote(e2)?;

        let undo_envs = a2.undo_local(812)?;
        assert_eq!(undo_envs.len(), 2);
        let mut seq = 3;
        for mut env in undo_envs {
            env.seq = seq;
            seq += 1;
            a2.apply_remote(env.clone())?;
            b2.apply_remote(env)?;
        }
        assert!(a2.can_redo());

        // Peer B unlocks and removes R1 while A2's redo entry has 2 forward ops
        // (forward[0] locks R2, forward[1] locks R1 -> mid-loop failure!).
        let mut unlock_r1 = b2
            .apply_local(
                Operation::Layout(LayoutCommand::LockObjects {
                    objects: crate::layout::several::Objects {
                        parts: vec![r1],
                        ..Default::default()
                    },
                    locked: false,
                }),
                813,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing unlock_r1".into()))?;
        unlock_r1.seq = seq;
        seq += 1;
        a2.apply_remote(unlock_r1.clone())?;
        b2.apply_remote(unlock_r1)?;

        let mut rm_env = b2
            .apply_local(
                Operation::Update(Box::new(crate::updates::ApplyUpdate {
                    expected_revision: b2.engine().revision(),
                    change: crate::updates::Change::Instance {
                        edit: crate::updates::InstanceChange::Remove { instance: r1 },
                    },
                    remove_conflicting_tracks: true,
                    merge_named_nets: false,
                })),
                814,
            )?
            .broadcast
            .ok_or_else(|| Error::Invalid("missing rm_env".into()))?;
        rm_env.seq = seq;
        a2.apply_remote(rm_env)?;

        let pre_redo_sha = a2.canonical_project_sha256()?;
        let pre_redo_pending = a2.pending_count();
        let pre_redo_seq = a2.next_client_op_seq;
        let r2_locked_before = a2
            .project()
            .placement_of(r2)
            .ok_or_else(|| Error::NotFound("R2 missing".into()))?
            .locked;
        assert!(!r2_locked_before);

        assert!(a2.redo_local(815).is_err());
        assert_eq!(a2.canonical_project_sha256()?, pre_redo_sha);
        assert_eq!(a2.pending_count(), pre_redo_pending);
        assert_eq!(a2.next_client_op_seq, pre_redo_seq);
        assert_eq!(
            a2.project()
                .placement_of(r2)
                .ok_or_else(|| Error::NotFound("R2 missing".into()))?
                .locked,
            r2_locked_before,
            "first op of failed multi-op redo must be rolled back"
        );
        assert!(a2.can_redo(), "failed redo entry must remain on redo stack");
        Ok(())
    }

    #[test]
    fn non_invertible_operation_blocks_undo_leapfrogging_and_clears_redo() -> Result<()> {
        let (base, base_hash) = demo_base()?;
        let r1 = base.project().instances[0].id;
        let r2 = base.project().instances[1].id;
        let orig_r1 = base
            .project()
            .placement_of(r1)
            .ok_or_else(|| Error::NotFound("R1 missing".into()))?
            .position_mm();

        let mut a = CollabSession::new(
            "room-barrier",
            "sess-a",
            CollabRole::Owner,
            base_hash,
            0,
            Some(IdLease {
                start: 10_000,
                end: 11_000,
            }),
            base.fork(),
        );

        // 1. Invertible edit: move R1.
        a.apply_local(
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![crate::layout::arrange::PartMove {
                    instance: r1,
                    position: [22.0, 12.0],
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
            900,
        )?;
        assert!(a.can_undo());

        // Undo & verify redo is available, then redo so R1 is at [22, 12], then undo so redo_stack is non-empty.
        a.undo_local(901)?;
        assert!(a.can_redo());
        a.redo_local(902)?;
        a.apply_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Before Non-Invertible".into(),
            }),
            903,
        )?;
        a.undo_local(904)?;
        assert!(
            a.can_redo(),
            "redo_stack should be non-empty before non-invertible op"
        );

        // 2. Non-invertible edit: remove R2 via ApplyUpdate (one of the 11 non-invertible Operation families).
        a.apply_local(
            Operation::Update(Box::new(crate::updates::ApplyUpdate {
                expected_revision: a.engine().revision(),
                change: crate::updates::Change::Instance {
                    edit: crate::updates::InstanceChange::Remove { instance: r2 },
                },
                remove_conflicting_tracks: true,
                merge_named_nets: false,
            })),
            905,
        )?;
        // Must clear redo_stack and refuse to leapfrog over Remove to undo MoveParts underneath!
        assert!(
            !a.can_redo(),
            "non-invertible op must clear stale redo stack"
        );
        assert!(
            !a.can_undo(),
            "can_undo must be false at a non-invertible barrier"
        );
        assert_eq!(a.undo_title(), None);

        let err = a.undo_local(906);
        assert!(matches!(err, Err(Error::History(_))));
        assert_eq!(
            err.as_ref().err().and_then(Error::rule),
            Some("collab.undo_unsupported")
        );
        // R1 MUST NOT have been silently moved back underneath the non-invertible Remove!
        assert_eq!(
            a.project()
                .placement_of(r1)
                .ok_or_else(|| Error::NotFound("R1 missing".into()))?
                .position_mm(),
            [22.0, 12.0]
        );
        assert_ne!(orig_r1, [22.0, 12.0]);

        // 3. A subsequent invertible edit CAN still be undone, and undo then stops at the barrier again.
        a.apply_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "After Barrier".into(),
            }),
            907,
        )?;
        assert!(a.can_undo());
        let envs = a.undo_local(908)?;
        assert_eq!(envs.len(), 1);
        assert_ne!(a.project().name, "After Barrier");

        // Next undo hits the non-invertible barrier again instead of leapfrogging to MoveParts!
        assert!(!a.can_undo());
        let err2 = a.undo_local(909);
        assert_eq!(
            err2.as_ref().err().and_then(Error::rule),
            Some("collab.undo_unsupported")
        );
        assert_eq!(
            a.project()
                .placement_of(r1)
                .ok_or_else(|| Error::NotFound("R1 missing".into()))?
                .position_mm(),
            [22.0, 12.0]
        );
        Ok(())
    }
}
