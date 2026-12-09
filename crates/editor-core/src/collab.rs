/// Paid-tier cooperative editing engine: optimistic local execution with
/// deterministic server-ordered rebase via [`crate::Engine::fork`], per-user
/// compensating undo/redo, disjoint ID leases, local-only boundaries (private
/// drafts and derived fill copper), and role permission ceiling enforcement.
///
/// Offline-first invariant: local-only projects never construct a
/// [`collab::CollabSession`] and never set [`crate::LocalIdLease`], preserving
/// sequential local ID allocation and zero network dependencies.
pub mod collab {
    use crate::commands::{InstanceCommand, LibraryCommand, Outcome};
    use crate::diagnostics::{Error, Result};
    use crate::format;
    use crate::ids::{ContentHash, Id};
    use crate::instances::blocks::BlockCommand;
    use crate::layout::{LayoutCommand, RouteRequest};
    use crate::library::Drafts;
    use crate::model::{LocalIdLease, Project, WireEnd};
    use crate::permission::Class;
    use crate::schematic::{SchematicCommand, WireTarget};
    use crate::{Engine, Evaluators, MAX_UNDO, Operation, Query, QueryResult};
    use serde::{Deserialize, Serialize};
    use sparksmith_parts_contract::hash::bytes_hash;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::sync::Arc;

    pub use sparksmith_parts_contract::collab::{
        CollabOpEnvelope, CollabPresence, CollabRole, IdLease,
    };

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
    pub fn is_local_only_operation(operation: &Operation) -> bool {
        match operation {
            Operation::Library(command) => matches!(
                command,
                LibraryCommand::NewDraft { .. }
                    | LibraryCommand::DraftFrom { .. }
                    | LibraryCommand::DraftClosure { .. }
                    | LibraryCommand::DraftPart { .. }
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
                    | LibraryCommand::ImportModel(_)
                    | LibraryCommand::PackArtwork { .. }
                    | LibraryCommand::PackageFromGenerator(_)
            ),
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
        undo_stack: Vec<CompensatingEntry>,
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
            self.role.can_edit() && !self.undo_stack.is_empty()
        }

        pub fn can_redo(&self) -> bool {
            self.role.can_edit() && !self.redo_stack.is_empty()
        }

        pub fn undo_title(&self) -> Option<&'static str> {
            self.undo_stack.last().map(|entry| entry.title)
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
        pub fn apply_local(
            &mut self,
            operation: Operation,
            now_unix: u64,
        ) -> Result<LocalApplyResult> {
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

            if record_undo
                && let Some(inverse) =
                    compute_inverse(&before_project, self.view.project(), &operation, &outcome)
            {
                if self.undo_stack.len() >= MAX_UNDO {
                    self.undo_stack.remove(0);
                }
                self.undo_stack.push(CompensatingEntry {
                    title: operation.title(),
                    inverse,
                    forward: vec![operation.clone()],
                });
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
        pub fn undo_local(
            &mut self,
            now_unix: u64,
        ) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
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
            let entry = self
                .undo_stack
                .pop()
                .ok_or_else(|| Error::History("nothing to undo".into()))?;
            let mut envelopes = Vec::with_capacity(entry.inverse.len());
            let mut redo_ops = Vec::new();
            for op in &entry.inverse {
                let before = self.view.project().clone();
                match self.apply_local_inner(op.clone(), Vec::new(), now_unix, evaluators, false) {
                    Ok(applied) => {
                        if let Some(inv_back) =
                            compute_inverse(&before, self.view.project(), op, &applied.outcome)
                        {
                            redo_ops.extend(inv_back);
                        }
                        if let Some(env) = applied.broadcast {
                            envelopes.push(env);
                        }
                    }
                    Err(err) => {
                        self.undo_stack.push(entry);
                        return Err(err);
                    }
                }
            }
            let forward = if redo_ops.is_empty() {
                entry.forward
            } else {
                redo_ops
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
        pub fn redo_local(
            &mut self,
            now_unix: u64,
        ) -> Result<Vec<CollabOpEnvelope<CollabOpPayload>>> {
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
            let mut envelopes = Vec::with_capacity(entry.forward.len());
            let mut new_inverse = Vec::new();
            for op in &entry.forward {
                let before = self.view.project().clone();
                match self.apply_local_inner(op.clone(), Vec::new(), now_unix, evaluators, false) {
                    Ok(applied) => {
                        if let Some(inv) =
                            compute_inverse(&before, self.view.project(), op, &applied.outcome)
                        {
                            new_inverse.extend(inv);
                        }
                        if let Some(env) = applied.broadcast {
                            envelopes.push(env);
                        }
                    }
                    Err(err) => {
                        self.redo_stack.push(entry);
                        return Err(err);
                    }
                }
            }
            let inverse = if new_inverse.is_empty() {
                entry.inverse
            } else {
                new_inverse
            };
            self.undo_stack.push(CompensatingEntry {
                title: entry.title,
                inverse,
                forward: entry.forward,
            });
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
            if envelope.seq != 0 && envelope.seq <= self.last_server_seq {
                return Ok(RemoteApplyReport {
                    server_seq: self.last_server_seq,
                    acknowledged_local: false,
                    duplicate: true,
                    conflicts: Vec::new(),
                });
            }

            let mut conflicts = Vec::new();

            // 1. Apply the confirmed operation to `self.confirmed`.
            let apply_res = apply_payload_to_engine(&mut self.confirmed, &envelope.payload, evaluators);
            self.confirmed.document.drafts = Arc::default();
            Arc::make_mut(&mut self.confirmed.document.project).clear_id_lease();

            if envelope.seq > self.last_server_seq {
                self.last_server_seq = envelope.seq;
            }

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
            rebased.document.drafts = local_drafts;

            // Keep `rebased` drafts valid if our own confirmed publish closed them.
            if acknowledged_local
                && let Operation::Library(
                    LibraryCommand::Publish { drafts, close: true }
                    | LibraryCommand::PublishWithParts { drafts, close: true, .. },
                ) = &envelope.payload.operation
            {
                let closed: BTreeSet<_> = drafts.iter().copied().collect();
                let mut kept = (*rebased.document.drafts).clone();
                kept.items.retain(|item| !closed.contains(&item.id));
                rebased.document.drafts = Arc::new(kept);
            }

            let mut surviving = VecDeque::with_capacity(self.pending_local.len());
            for pending in self.pending_local.drain(..) {
                let res = apply_payload_to_engine(&mut rebased, &pending.payload, evaluators);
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
            let mut merged = (*prev).clone();
            for item in &published.items {
                if let Some(existing) = merged.items.iter_mut().find(|d| d.id == item.id) {
                    *existing = item.clone();
                } else {
                    merged.items.push(item.clone());
                }
            }
            engine.document.drafts = Arc::new(merged);
            Some(prev)
        } else {
            None
        };

        let lease = payload.id_lease.map(LocalIdLease::from_contract);
        Arc::make_mut(&mut engine.document.project).set_id_lease(lease);
        let rev = engine.revision();
        let res = engine.apply_hosted(rev, payload.operation.clone(), evaluators);
        Arc::make_mut(&mut engine.document.project).clear_id_lease();

        if let Some(prev) = saved_drafts
            && res.is_err()
        {
            engine.document.drafts = prev;
        }
        res.map(|_| ())
    }

    fn extract_published_drafts(engine: &Engine, operation: &Operation) -> Option<Drafts> {
        let draft_ids: &[crate::ids::DefinitionId] = match operation {
            Operation::Library(LibraryCommand::Publish { drafts, .. })
            | Operation::Library(LibraryCommand::PublishWithParts { drafts, .. }) => drafts,
            _ => return None,
        };
        let wanted: BTreeSet<_> = draft_ids.iter().copied().collect();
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
            SchematicCommand::RenameProject { .. } => vec![Operation::Schematic(
                SchematicCommand::RenameProject {
                    name: before.name.clone(),
                },
            )],
            SchematicCommand::SetProperties { .. } => vec![Operation::Schematic(
                SchematicCommand::SetProperties {
                    properties: before.properties.clone(),
                },
            )],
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
            LayoutCommand::Move { instance, .. } => {
                let old = before.placement_of(*instance)?;
                vec![Operation::Layout(LayoutCommand::Move {
                    instance: *instance,
                    position: old.position,
                    rotation_deg: old.rotation_deg,
                    layer: old.layer,
                })]
            }
            LayoutCommand::SetPlacementLock { instance, .. } => {
                let old = before.placement_of(*instance)?;
                vec![Operation::Layout(LayoutCommand::SetPlacementLock {
                    instance: *instance,
                    locked: old.locked,
                })]
            }
            LayoutCommand::SetBoardSize { .. } => {
                vec![Operation::Layout(LayoutCommand::SetBoardSize {
                    size: before.board_size,
                })]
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
                vec![Operation::Layout(LayoutCommand::DeleteVia { id: *via })]
            }
            LayoutCommand::MoveVia { id, .. } => {
                let old = before.via(*id)?;
                vec![Operation::Layout(LayoutCommand::MoveVia {
                    id: *id,
                    position: old.position,
                })]
            }
            LayoutCommand::SetViaLock { id, .. } => {
                let old = before.via(*id)?;
                vec![Operation::Layout(LayoutCommand::SetViaLock {
                    id: *id,
                    locked: old.locked,
                })]
            }
            LayoutCommand::SetViaTented { id, .. } => {
                let old = before.via(*id)?;
                vec![Operation::Layout(LayoutCommand::SetViaTented {
                    id: *id,
                    tented: old.tented,
                })]
            }
            LayoutCommand::Route { .. } => {
                let before_ids: BTreeSet<Id> = before.tracks.iter().map(|t| t.id).collect();
                let added: Vec<Operation> = after
                    .tracks
                    .iter()
                    .filter(|t| !before_ids.contains(&t.id))
                    .map(|t| Operation::Layout(LayoutCommand::DeleteTrack { id: t.id }))
                    .collect();
                if added.is_empty() {
                    return None;
                }
                added
            }
            LayoutCommand::DeleteTrack { id } => {
                let old = before.tracks.iter().find(|t| t.id == *id)?;
                vec![Operation::Layout(LayoutCommand::Route {
                    request: RouteRequest {
                        net: old.net,
                        start: old.start,
                        end: old.end,
                        width: old.width,
                        layer: old.layer,
                    },
                })]
            }
            LayoutCommand::SetTrackLock { id, .. } => {
                let old = before.tracks.iter().find(|t| t.id == *id)?;
                vec![Operation::Layout(LayoutCommand::SetTrackLock {
                    id: *id,
                    locked: old.locked,
                })]
            }
            LayoutCommand::SetTrack { id, .. } => {
                let old = before.tracks.iter().find(|t| t.id == *id)?;
                vec![Operation::Layout(LayoutCommand::SetTrack {
                    id: *id,
                    width: Some(old.width),
                    layer: Some(old.layer),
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
        fn local_project_without_lease_allocates_sequentially_and_never_persists_lease()
        -> Result<()> {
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
            let Outcome::InstancePlaced {
                instance: id_a, ..
            } = place_a.outcome
            else {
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
            let Outcome::InstancePlaced {
                instance: id_b, ..
            } = place_b.outcome
            else {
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
            assert_eq!(b.canonical_project_json()?, viewer.canonical_project_json()?);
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
                    Operation::Layout(LayoutCommand::Move {
                        instance: r1,
                        position: [22.0, 12.0],
                        rotation_deg: 90.0,
                        layer: Layer::Top,
                    }),
                    200,
                )?
                .broadcast
                .ok_or_else(|| Error::Invalid("expected env1".into()))?;
            env1.seq = 1;

            let mut env2 = b
                .apply_local(
                    Operation::Layout(LayoutCommand::Move {
                        instance: r2,
                        position: [34.0, 18.0],
                        rotation_deg: 180.0,
                        layer: Layer::Top,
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
            assert_eq!(p_a_r1.position, [8.0, 8.0]);
            assert_eq!(p_a_r1.rotation_deg, 0.0);
            assert_eq!(p_a_r2.position, [34.0, 18.0]);
            assert_eq!(p_a_r2.rotation_deg, 180.0);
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
            assert!(a.engine().drafts().items.iter().any(|d| d.meta.name == "Private Draft"));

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
                .apply_local(Operation::Schematic(SchematicCommand::RemoveLabel { label }), 302)?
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
            assert!(a.engine().drafts().items.iter().any(|d| d.meta.name == "Private Draft"));
            Ok(())
        }
    }
}
