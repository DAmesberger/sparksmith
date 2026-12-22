//! Project-scoped multi-thread chat workspace and zero-pollution ephemeral
//! `"Quick Ask / Help"` mode (`v0.3.0` Track 6).
//!
//! ## Invariants
//! - **Exact KV-cache preservation across thread & project switches:**
//!   Parking a Design thread preserves its exact untouched `history: Vec<Message>`
//!   and `Conversation` state without clearing or mutating any prefix message.
//!   Up to [`MAX_THREADS_PER_PROJECT`] (`16`) threads are kept per project and
//!   up to [`MAX_ARCHIVED_PROJECTS`] (`8`) inactive projects stay archived in
//!   memory across project switches, plus lightweight JSON persistence under
//!   `<data_dir>/assistant-threads/`.
//! - **Zero-pollution `"Quick Ask / Help"` isolation:**
//!   Quick Ask maintains its own ephemeral state (`QuickAskState`), runs against
//!   a forked read-only `Engine` snapshot with `AgentRole::QuickAsk` and
//!   `Isolation::ReadOnly`, never modifies the active Design thread's `history`,
//!   never opens a `project.turn_begin` undo step, never mutates `Engine`, and
//!   works even while a Design build turn or workflow run is actively running.
use super::RunDone;
use super::conversation::{Conversation, Item};
use serde_json::{Value, json};
use sparksmith_assist::model::{Message, Part, Role};
use sparksmith_core::Engine;
use sparksmith_core::help::{Block, HelpEntry, Inline};
use sparksmith_help_search::{Audience, Search};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// Maximum named chat threads kept per open project.
pub const MAX_THREADS_PER_PROJECT: usize = 16;
/// Maximum inactive project thread workspaces retained in memory across project switches.
pub const MAX_ARCHIVED_PROJECTS: usize = 8;
/// Maximum ephemeral Q&A entries kept in Quick Ask mode.
pub const MAX_QUICK_ASK_TURNS: usize = 32;
/// Maximum completed prior Q&A turns carried into a Quick Ask follow-up request.
pub const MAX_QUICK_ASK_PRIOR_TURNS: usize = 12;
/// Approximate UTF-8 byte budget for prior Q&A turns carried into Quick Ask follow-ups.
pub const MAX_QUICK_ASK_PRIOR_BYTES: usize = 12 * 1024;
/// Maximum answer length (in characters) for a single completed Quick Ask entry to
/// transfer directly into Design Chat without running a 1-shot LLM distillation pass.
pub const QUICK_ASK_DIRECT_HANDOFF_MAX_CHARS: usize = 360;
/// Top offline help articles pre-injected into every Quick Ask prompt.
pub const QUICK_ASK_HELP_HITS: usize = 4;
/// Top live project issues included in the read-only [`ProjectDigest`].
pub const QUICK_ASK_DIGEST_ISSUES: usize = 5;
/// Default title of a project's initial design thread.
pub const DEFAULT_MAIN_THREAD_TITLE: &str = "Main Design";
/// Prefix for ephemeral per-session untitled document thread keys.
const UNTITLED_PROJECT_KEY_PREFIX: &str = "untitled-";
/// Persistence file schema version.
const PERSIST_FORMAT: u32 = 1;

/// Generate a fresh unique 128-bit UUIDv4 key for an unsaved untitled document
/// so two untitled documents never collide within or across app launches.
pub fn fresh_untitled_project_key() -> String {
    format!(
        "{UNTITLED_PROJECT_KEY_PREFIX}{}",
        sparksmith_assist::model::new_harness_run_id()
    )
}

/// Whether `key` identifies an unsaved untitled document (never persisted to or
/// loaded from the on-disk thread store).
pub fn is_untitled_project_key(key: &str) -> bool {
    key == "untitled" || key.starts_with(UNTITLED_PROJECT_KEY_PREFIX)
}
/// Maximum persisted thread file size read back from disk (8 MiB).
const MAX_PERSIST_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum length of a user-edited thread title.
pub const MAX_THREAD_TITLE_CHARS: usize = 48;

/// Static concise read-only system prompt for multi-turn `"Quick Ask / Help"` mode.
pub const QUICK_ASK_SYSTEM_PROMPT: &str = "\
You are Sparksmith Quick Ask, a fast multi-turn read-only Help, brainstorming, and board Q&A assistant.\n\
Use earlier Quick Ask turns for conversational continuity when the engineer follows up on part trade-offs, architecture ideas, DRC/ERC questions, or Sparksmith usage.\n\
Answer the person's question directly in 1–5 concise bullets or a short paragraph.\n\
Ground your answer in the current turn's pre-injected Sparksmith help articles and read-only <project_digest> first.\n\
Only call read-only tools (`find`, `describe` with `detail: \"input\"`, `query`) when a specific board fact is missing from the digest.\n\
NEVER attempt edits, file writes, or window mutations (`apply`, `act`, `show`), and NEVER claim you changed the board.\n\
If the discussion implies an edit the person might want applied, end with a short suggestion that they can click \"Summarize & Transfer →\" (or \"Continue in Design Chat →\" on a single answer).";

/// Static 1-shot no-tools system prompt that distills a completed multi-turn
/// Quick Ask side-quest into a concise (<= 120 words) engineering handoff brief
/// for the main Design Chat composer.
pub const QUICK_ASK_SUMMARIZE_SYSTEM_PROMPT: &str = "\
You are distilling a read-only Sparksmith Quick Ask conversation into a concise engineering handoff prompt for the main Design Chat.\n\
Write at most 120 words in clean Markdown covering only:\n\
- **Decision / Result**: the conclusion settled on.\n\
- **Chosen parts / specs**: concrete part numbers, values, constraints, or pin/rail specs.\n\
- **Requested Design action**: the exact edit or next step to apply to the board.\n\
Strictly omit exploratory dead ends, rejected ideas, greetings, and Sparksmith app-help chatter.\n\
Output only the ready-to-send prompt for the Design assistant, with no preamble or meta commentary.";

/// Active view inside the Assistant column header (`[Design | Quick Ask]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatView {
    #[default]
    Design,
    QuickAsk,
}

/// Summary row for rendering the compact thread switcher menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSummary {
    pub id: String,
    pub title: String,
    pub is_active: bool,
    pub message_count: usize,
}

/// Live fields of the active Design thread borrowed from [`super::Assistant`]
/// during thread/project park & restore operations.
pub struct ActiveThreadSlot<'a> {
    pub conversation: &'a mut Conversation,
    pub history: &'a mut Vec<Message>,
    pub notes: &'a mut Vec<String>,
    pub runs: &'a mut Vec<RunDone>,
    pub expanded: &'a mut HashSet<usize>,
    pub expanded_groups: &'a mut HashSet<usize>,
}

/// One parked Design chat thread (exact untouched `history: Vec<Message>`).
pub struct DesignThread {
    pub id: String,
    pub title: String,
    pub conversation: Conversation,
    pub history: Vec<Message>,
    pub notes: Vec<String>,
    pub runs: Vec<RunDone>,
    pub expanded: HashSet<usize>,
    pub expanded_groups: HashSet<usize>,
    pub updated_order: u64,
}

impl DesignThread {
    fn blank(id: String, title: String, template: &Conversation, order: u64) -> Self {
        let mut conversation = Conversation::default();
        copy_policy_settings(template, &mut conversation);
        Self {
            id,
            title,
            conversation,
            history: Vec::new(),
            notes: Vec::new(),
            runs: Vec::new(),
            expanded: HashSet::new(),
            expanded_groups: HashSet::new(),
            updated_order: order,
        }
    }
}

/// Copy non-transcript preferences (mode, provider, privacy locks, hub slug)
/// from one conversation to a newly created thread on the same project.
fn copy_policy_settings(src: &Conversation, dst: &mut Conversation) {
    dst.mode = src.mode;
    dst.provider = src.provider;
    dst.ai_privacy_mode = src.ai_privacy_mode;
    dst.locked_sovereign = src.locked_sovereign;
    dst.plan_locked_sovereign = src.plan_locked_sovereign;
    dst.allowed_ai_modes = src.allowed_ai_modes.clone();
    dst.hub_project = src.hub_project.clone();
}

/// Parked thread set for an inactive project (preserved in memory up to
/// [`MAX_ARCHIVED_PROJECTS`]).
struct ArchivedProject {
    project_key: String,
    active_thread_id: String,
    threads: Vec<DesignThread>,
}

/// Manages per-project named Design chat threads and cross-project thread
/// archival with 100% KV-cache-safe `history: Vec<Message>` preservation.
///
/// The currently active thread lives directly on `Assistant::{conversation,
/// history, notes, runs, expanded, expanded_groups}` so existing code and tests
/// continue to read them directly; non-active threads for the active project
/// sit parked in `parked_threads`.
pub struct ProjectThreadWorkspace {
    project_key: String,
    active_thread_id: String,
    active_thread_title: String,
    active_updated_order: u64,
    parked_threads: Vec<DesignThread>,
    archived_projects: VecDeque<ArchivedProject>,
    next_thread_seq: u64,
    next_order: u64,
}

impl Default for ProjectThreadWorkspace {
    fn default() -> Self {
        Self {
            project_key: fresh_untitled_project_key(),
            active_thread_id: "t-1".to_owned(),
            active_thread_title: DEFAULT_MAIN_THREAD_TITLE.to_owned(),
            active_updated_order: 1,
            parked_threads: Vec::new(),
            archived_projects: VecDeque::new(),
            next_thread_seq: 2,
            next_order: 2,
        }
    }
}

impl ProjectThreadWorkspace {
    #[cfg(test)]
    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    pub fn is_untitled(&self) -> bool {
        is_untitled_project_key(&self.project_key)
    }

    pub fn active_thread_id(&self) -> &str {
        &self.active_thread_id
    }

    pub fn active_thread_title(&self) -> &str {
        &self.active_thread_title
    }

    pub fn thread_count(&self) -> usize {
        1 + self.parked_threads.len()
    }

    #[cfg(test)]
    pub fn archived_project_count(&self) -> usize {
        self.archived_projects.len()
    }

    /// Ordered summaries for the header thread switcher (`active` thread plus all
    /// parked threads for the current project, most recently used first).
    pub fn summaries(&self, active_history: &[Message]) -> Vec<ThreadSummary> {
        let mut rows: Vec<(u64, ThreadSummary)> = Vec::with_capacity(self.thread_count());
        rows.push((
            self.active_updated_order,
            ThreadSummary {
                id: self.active_thread_id.clone(),
                title: self.active_thread_title.clone(),
                is_active: true,
                message_count: active_history.len(),
            },
        ));
        for thread in &self.parked_threads {
            rows.push((
                thread.updated_order,
                ThreadSummary {
                    id: thread.id.clone(),
                    title: thread.title.clone(),
                    is_active: false,
                    message_count: thread.history.len(),
                },
            ));
        }
        rows.sort_by_key(|b| std::cmp::Reverse(b.0));
        rows.into_iter().map(|(_, s)| s).collect()
    }

    /// Auto-title a fresh default-named thread from its first user message.
    pub fn maybe_auto_title_active(&mut self, first_message: &str) {
        let is_generic = self.active_thread_title == DEFAULT_MAIN_THREAD_TITLE
            || self.active_thread_title.starts_with("Thread ");
        if !is_generic {
            return;
        }
        let cleaned = sanitize_title(first_message);
        if !cleaned.is_empty() {
            self.active_thread_title = cleaned;
        }
        self.active_updated_order = self.bump_order();
    }

    /// Park the current active thread untouched and create + activate a new
    /// named thread on the current project (evicting the oldest parked thread if
    /// already at [`MAX_THREADS_PER_PROJECT`]).
    pub fn create_and_switch(
        &mut self,
        slot: ActiveThreadSlot<'_>,
        custom_title: Option<&str>,
    ) -> String {
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.saturating_add(1);
        let new_id = format!("t-{seq}");
        let new_title = custom_title
            .map(sanitize_title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Thread {seq}"));
        let order = self.bump_order();

        let mut fresh_conv = Conversation::default();
        copy_policy_settings(slot.conversation, &mut fresh_conv);

        // Swap out the active thread and park it intact (zero history mutation!).
        let parked = DesignThread {
            id: std::mem::replace(&mut self.active_thread_id, new_id.clone()),
            title: std::mem::replace(&mut self.active_thread_title, new_title),
            conversation: std::mem::replace(slot.conversation, fresh_conv),
            history: std::mem::take(slot.history),
            notes: std::mem::take(slot.notes),
            runs: std::mem::take(slot.runs),
            expanded: std::mem::take(slot.expanded),
            expanded_groups: std::mem::take(slot.expanded_groups),
            updated_order: self.active_updated_order,
        };
        self.active_updated_order = order;
        self.parked_threads.push(parked);
        self.enforce_thread_limit();
        new_id
    }

    /// Switch to an existing parked thread `target_id` on the current project,
    /// parking the current active thread's exact `history: Vec<Message>` intact.
    pub fn switch_to(&mut self, target_id: &str, slot: ActiveThreadSlot<'_>) -> bool {
        if target_id == self.active_thread_id {
            return true;
        }
        let Some(pos) = self.parked_threads.iter().position(|t| t.id == target_id) else {
            return false;
        };
        let target = self.parked_threads.remove(pos);
        let order = self.bump_order();
        let parked = DesignThread {
            id: std::mem::replace(&mut self.active_thread_id, target.id),
            title: std::mem::replace(&mut self.active_thread_title, target.title),
            conversation: std::mem::replace(slot.conversation, target.conversation),
            history: std::mem::replace(slot.history, target.history),
            notes: std::mem::replace(slot.notes, target.notes),
            runs: std::mem::replace(slot.runs, target.runs),
            expanded: std::mem::replace(slot.expanded, target.expanded),
            expanded_groups: std::mem::replace(slot.expanded_groups, target.expanded_groups),
            updated_order: self.active_updated_order,
        };
        self.active_updated_order = order;
        self.parked_threads.push(parked);
        true
    }

    /// Rename a thread (active or parked) on the current project.
    pub fn rename(&mut self, thread_id: &str, new_title: &str) -> bool {
        let cleaned = sanitize_title(new_title);
        if cleaned.is_empty() {
            return false;
        }
        if thread_id == self.active_thread_id {
            self.active_thread_title = cleaned;
            return true;
        }
        if let Some(t) = self.parked_threads.iter_mut().find(|t| t.id == thread_id) {
            t.title = cleaned;
            return true;
        }
        false
    }

    /// Delete a thread by id. If the active thread is deleted, switches to the
    /// most recent remaining parked thread (or resets to a fresh `"Main Design"`
    /// thread if it was the only thread).
    pub fn delete(&mut self, thread_id: &str, slot: ActiveThreadSlot<'_>) -> bool {
        if thread_id != self.active_thread_id {
            let before = self.parked_threads.len();
            self.parked_threads.retain(|t| t.id != thread_id);
            return self.parked_threads.len() != before;
        }
        if let Some((best_idx, _)) = self
            .parked_threads
            .iter()
            .enumerate()
            .max_by_key(|(_, t)| t.updated_order)
        {
            let next = self.parked_threads.remove(best_idx);
            self.active_thread_id = next.id;
            self.active_thread_title = next.title;
            self.active_updated_order = self.bump_order();
            *slot.conversation = next.conversation;
            *slot.history = next.history;
            *slot.notes = next.notes;
            *slot.runs = next.runs;
            *slot.expanded = next.expanded;
            *slot.expanded_groups = next.expanded_groups;
            return true;
        }
        // Deleting the last remaining thread starts a clean "Main Design" thread.
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.saturating_add(1);
        let mut fresh_conv = Conversation::default();
        copy_policy_settings(slot.conversation, &mut fresh_conv);
        self.active_thread_id = format!("t-{seq}");
        self.active_thread_title = DEFAULT_MAIN_THREAD_TITLE.to_owned();
        self.active_updated_order = self.bump_order();
        *slot.conversation = fresh_conv;
        slot.history.clear();
        slot.notes.clear();
        slot.runs.clear();
        slot.expanded.clear();
        slot.expanded_groups.clear();
        true
    }

    /// Archive the current project's threads (up to [`MAX_ARCHIVED_PROJECTS`])
    /// and restore any archived threads for `new_project_key` (or start a fresh
    /// `"Main Design"` thread if none exist).
    pub fn switch_project(
        &mut self,
        new_project_key: String,
        slot: ActiveThreadSlot<'_>,
        persist_dir: Option<&Path>,
    ) {
        let new_key = if new_project_key.trim().is_empty() {
            fresh_untitled_project_key()
        } else {
            new_project_key
        };

        // Persist the outgoing project before archiving it (never persist untitled
        // documents to disk: they have no stable user path and cannot be reopened).
        if let Some(dir) = persist_dir
            && !self.is_untitled()
        {
            let _ = self.save_current_project(dir, slot.conversation, slot.history);
        }

        // Archive current project (only if it has any content or parked threads).
        let has_content = !slot.history.is_empty()
            || !slot.conversation.items.is_empty()
            || !self.parked_threads.is_empty();
        if has_content {
            let mut all_threads = Vec::with_capacity(1 + self.parked_threads.len());
            let mut policy_template = Conversation::default();
            copy_policy_settings(slot.conversation, &mut policy_template);
            all_threads.push(DesignThread {
                id: self.active_thread_id.clone(),
                title: self.active_thread_title.clone(),
                conversation: std::mem::replace(slot.conversation, policy_template),
                history: std::mem::take(slot.history),
                notes: std::mem::take(slot.notes),
                runs: std::mem::take(slot.runs),
                expanded: std::mem::take(slot.expanded),
                expanded_groups: std::mem::take(slot.expanded_groups),
                updated_order: self.active_updated_order,
            });
            all_threads.extend(std::mem::take(&mut self.parked_threads));
            let old_key = self.project_key.clone();
            self.archived_projects.retain(|p| p.project_key != old_key);
            self.archived_projects.push_back(ArchivedProject {
                project_key: old_key,
                active_thread_id: self.active_thread_id.clone(),
                threads: all_threads,
            });
            while self.archived_projects.len() > MAX_ARCHIVED_PROJECTS {
                let _ = self.archived_projects.pop_front();
            }
        } else {
            let mut policy_template = Conversation::default();
            copy_policy_settings(slot.conversation, &mut policy_template);
            *slot.conversation = policy_template;
            slot.history.clear();
            slot.notes.clear();
            slot.runs.clear();
            slot.expanded.clear();
            slot.expanded_groups.clear();
            self.parked_threads.clear();
        }

        self.project_key = new_key.clone();

        // 1. Try restoring from in-memory archive (exact full Conversation + history).
        if let Some(pos) = self
            .archived_projects
            .iter()
            .position(|p| p.project_key == new_key)
            && let Some(mut restored) = self.archived_projects.remove(pos)
        {
            let active_idx = restored
                .threads
                .iter()
                .position(|t| t.id == restored.active_thread_id)
                .unwrap_or(0);
            if !restored.threads.is_empty() {
                let active = restored.threads.remove(active_idx);
                self.active_thread_id = active.id;
                self.active_thread_title = active.title;
                self.active_updated_order = self.bump_order();
                *slot.conversation = active.conversation;
                *slot.history = active.history;
                *slot.notes = active.notes;
                *slot.runs = active.runs;
                *slot.expanded = active.expanded;
                *slot.expanded_groups = active.expanded_groups;
                self.parked_threads = restored.threads;
                return;
            }
        }

        // 2. Try loading persisted threads from disk if available (never for untitled docs).
        if let Some(dir) = persist_dir
            && !is_untitled_project_key(&new_key)
            && let Ok(Some(loaded)) = load_persisted_project(dir, &new_key)
            && !loaded.threads.is_empty()
        {
            self.restore_persisted(loaded, slot);
            return;
        }

        // 3. Fresh project: start a clean "Main Design" thread.
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.saturating_add(1);
        self.active_thread_id = format!("t-{seq}");
        self.active_thread_title = DEFAULT_MAIN_THREAD_TITLE.to_owned();
        self.active_updated_order = self.bump_order();
        self.parked_threads.clear();
    }

    /// Re-key the active project's threads when a document is saved for the first
    /// time (untitled -> path) or saved to a new path (`Save As`), keeping the live
    /// conversation, `history`, and parked threads intact and persisting them under
    /// the new path key.
    pub fn migrate_project_key(
        &mut self,
        new_project_key: String,
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        let trimmed = new_project_key.trim();
        if trimmed.is_empty() || trimmed == self.project_key {
            return false;
        }
        let next_key = trimmed.to_owned();
        self.project_key = next_key.clone();
        self.archived_projects
            .retain(|p| p.project_key != next_key);

        let has_content = !active_history.is_empty()
            || !active_conv.items.is_empty()
            || !self.parked_threads.is_empty();
        if has_content
            && let Some(dir) = persist_dir
            && !self.is_untitled()
        {
            let _ = self.save_current_project(dir, active_conv, active_history);
        }
        true
    }

    /// Switch the workspace to `new_project_key` after the assistant itself opened
    /// another project (`FileChange::Opened` / `FileChange::New` with `own = true`)
    /// while its turn continues:
    /// - Saves and archives the outgoing project's threads under the outgoing key.
    /// - Loads the target project's archived or persisted threads into
    ///   `parked_threads` without deleting or overwriting them.
    /// - Keeps the active assistant turn running cleanly as a fresh non-colliding
    ///   thread alongside the target project's preserved threads.
    pub fn assistant_opened_project(
        &mut self,
        new_project_key: Option<&str>,
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        let next_key = match new_project_key.map(str::trim).filter(|s| !s.is_empty()) {
            Some(key) => key.to_owned(),
            None => fresh_untitled_project_key(),
        };
        if next_key == self.project_key {
            return false;
        }

        // 1. Preserve outgoing project A's threads (persist on disk if non-untitled
        //    and archive in memory) without clearing the active turn's live slot.
        let outgoing_has_active = !active_history.is_empty() || !active_conv.items.is_empty();
        if let Some(dir) = persist_dir
            && !self.is_untitled()
            && (outgoing_has_active || !self.parked_threads.is_empty())
        {
            let _ = self.save_current_project(dir, active_conv, active_history);
        }
        let mut outgoing_threads = Vec::new();
        if outgoing_has_active {
            let mut policy_template = Conversation::default();
            copy_policy_settings(active_conv, &mut policy_template);
            let snapshot = PersistedThread::from_live(
                &self.active_thread_id,
                &self.active_thread_title,
                self.active_updated_order,
                active_conv,
                active_history,
            )
            .into_live(&policy_template);
            outgoing_threads.push(snapshot);
        }
        outgoing_threads.extend(std::mem::take(&mut self.parked_threads));
        if !outgoing_threads.is_empty() {
            let old_key = self.project_key.clone();
            self.archived_projects.retain(|p| p.project_key != old_key);
            self.archived_projects.push_back(ArchivedProject {
                project_key: old_key,
                active_thread_id: self.active_thread_id.clone(),
                threads: outgoing_threads,
            });
            while self.archived_projects.len() > MAX_ARCHIVED_PROJECTS {
                let _ = self.archived_projects.pop_front();
            }
        }

        // 2. Load target project B's existing archived or persisted threads into
        //    `parked_threads` without deleting or overwriting them.
        let mut target_threads: Vec<DesignThread> = if let Some(pos) = self
            .archived_projects
            .iter()
            .position(|p| p.project_key == next_key)
            && let Some(restored) = self.archived_projects.remove(pos)
        {
            restored.threads
        } else if let Some(dir) = persist_dir
            && !is_untitled_project_key(&next_key)
            && let Ok(Some(loaded)) = load_persisted_project(dir, &next_key)
            && !loaded.threads.is_empty()
        {
            let mut policy_template = Conversation::default();
            copy_policy_settings(active_conv, &mut policy_template);
            loaded
                .threads
                .into_iter()
                .map(|p| p.into_live(&policy_template))
                .collect()
        } else {
            Vec::new()
        };

        // 3. Switch project_key to B, keep target threads parked, and give the
        //    continuing assistant turn a fresh non-colliding thread id.
        self.project_key = next_key;
        if target_threads.len() >= MAX_THREADS_PER_PROJECT {
            target_threads.sort_by_key(|t| std::cmp::Reverse(t.updated_order));
            target_threads.truncate(MAX_THREADS_PER_PROJECT.saturating_sub(1));
        }
        self.parked_threads = target_threads;
        self.sync_sequence_counters();
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.saturating_add(1);
        self.active_thread_id = format!("t-{seq}");
        self.active_updated_order = self.bump_order();

        // 4. Persist B with the continuing turn + all preserved target threads.
        if let Some(dir) = persist_dir
            && !self.is_untitled()
            && (outgoing_has_active || !self.parked_threads.is_empty())
        {
            let _ = self.save_current_project(dir, active_conv, active_history);
        }
        true
    }

    /// Save the current project's threads (active + parked) to `dir` as JSON.
    pub fn save_current_project(
        &self,
        dir: &Path,
        active_conv: &Conversation,
        active_history: &[Message],
    ) -> Result<PathBuf, String> {
        if self.is_untitled() {
            return Err("untitled documents are not persisted to disk".into());
        }
        let mut threads = Vec::with_capacity(self.thread_count());
        threads.push(PersistedThread::from_live(
            &self.active_thread_id,
            &self.active_thread_title,
            self.active_updated_order,
            active_conv,
            active_history,
        ));
        for t in &self.parked_threads {
            threads.push(PersistedThread::from_live(
                &t.id,
                &t.title,
                t.updated_order,
                &t.conversation,
                &t.history,
            ));
        }
        let payload = PersistedProjectThreads {
            format: PERSIST_FORMAT,
            project_key: self.project_key.clone(),
            active_thread_id: self.active_thread_id.clone(),
            threads,
        };
        save_persisted_project(dir, &payload)
    }

    /// Load persisted threads for `project_key` into the active workspace if
    /// present on disk.
    #[cfg(test)]
    pub fn load_project_from_disk(
        &mut self,
        dir: &Path,
        project_key: &str,
        slot: ActiveThreadSlot<'_>,
    ) -> Result<bool, String> {
        self.project_key = if project_key.trim().is_empty() {
            fresh_untitled_project_key()
        } else {
            project_key.to_owned()
        };
        if self.is_untitled() {
            return Ok(false);
        }
        let Some(loaded) = load_persisted_project(dir, &self.project_key)? else {
            return Ok(false);
        };
        if loaded.threads.is_empty() {
            return Ok(false);
        }
        self.restore_persisted(loaded, slot);
        Ok(true)
    }

    fn restore_persisted(
        &mut self,
        mut loaded: PersistedProjectThreads,
        slot: ActiveThreadSlot<'_>,
    ) {
        let mut policy_template = Conversation::default();
        copy_policy_settings(slot.conversation, &mut policy_template);

        let active_idx = loaded
            .threads
            .iter()
            .position(|t| t.id == loaded.active_thread_id)
            .unwrap_or(0);
        let active_p = loaded.threads.remove(active_idx);
        let active = active_p.into_live(&policy_template);
        self.active_thread_id = active.id;
        self.active_thread_title = active.title;
        self.active_updated_order = active.updated_order.max(self.bump_order());
        *slot.conversation = active.conversation;
        *slot.history = active.history;
        slot.notes.clear();
        slot.runs.clear();
        slot.expanded.clear();
        slot.expanded_groups.clear();

        self.parked_threads = loaded
            .threads
            .into_iter()
            .take(MAX_THREADS_PER_PROJECT.saturating_sub(1))
            .map(|p| p.into_live(&policy_template))
            .collect();
        self.sync_sequence_counters();
    }

    fn sync_sequence_counters(&mut self) {
        let parse_seq = |id: &str| -> u64 {
            id.strip_prefix("t-")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let max_seq = std::iter::once(parse_seq(&self.active_thread_id))
            .chain(self.parked_threads.iter().map(|t| parse_seq(&t.id)))
            .max()
            .unwrap_or(1);
        self.next_thread_seq = self.next_thread_seq.max(max_seq.saturating_add(1));
        let max_ord = std::iter::once(self.active_updated_order)
            .chain(self.parked_threads.iter().map(|t| t.updated_order))
            .max()
            .unwrap_or(1);
        self.next_order = self.next_order.max(max_ord.saturating_add(1));
    }

    fn enforce_thread_limit(&mut self) {
        while self.parked_threads.len() + 1 > MAX_THREADS_PER_PROJECT {
            if let Some((oldest_idx, _)) = self
                .parked_threads
                .iter()
                .enumerate()
                .min_by_key(|(_, t)| t.updated_order)
            {
                let _ = self.parked_threads.remove(oldest_idx);
            } else {
                break;
            }
        }
    }

    fn bump_order(&mut self) -> u64 {
        let n = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        n
    }
}

impl super::Assistant {
    /// Switch the assistant's thread workspace when the assistant itself opened
    /// another project (`FileChange::Opened` / `FileChange::New` with `own = true`):
    /// preserves outgoing project A's threads and target project B's existing
    /// archived/persisted threads while keeping the active turn running.
    pub fn document_assistant_opened(&mut self, project_key: Option<&str>) {
        let persist_dir = self.threads_persist_dir();
        let _ = self.threads.assistant_opened_project(
            project_key,
            &self.conversation,
            &self.history,
            persist_dir.as_deref(),
        );
    }
}

/// Sanitize a user-entered or auto-derived thread title.
pub fn sanitize_title(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or_default().trim();
    let collapsed: String = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= MAX_THREAD_TITLE_CHARS {
        collapsed
    } else {
        let mut cut: String = collapsed
            .chars()
            .take(MAX_THREAD_TITLE_CHARS.saturating_sub(1))
            .collect();
        cut.push('…');
        cut
    }
}

// ---------------------------------------------------------------------------
// Thread Persistence (`<data_dir>/assistant-threads/<hash>.json`)

#[derive(Clone, Debug, PartialEq)]
enum PersistedTranscriptItem {
    You { text: String, context: String },
    Reply { text: String },
}

impl PersistedTranscriptItem {
    fn to_json(&self) -> Value {
        match self {
            Self::You { text, context } => json!({
                "kind": "you",
                "text": text,
                "context": context,
            }),
            Self::Reply { text } => json!({
                "kind": "reply",
                "text": text,
            }),
        }
    }

    fn from_json(v: &Value) -> Option<Self> {
        match v["kind"].as_str()? {
            "you" => Some(Self::You {
                text: v["text"].as_str()?.to_owned(),
                context: v["context"].as_str().unwrap_or_default().to_owned(),
            }),
            "reply" => Some(Self::Reply {
                text: v["text"].as_str()?.to_owned(),
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PersistedThread {
    id: String,
    title: String,
    updated_order: u64,
    harness_run_id: String,
    harness_turn: u32,
    history: Vec<Message>,
    transcript: Vec<PersistedTranscriptItem>,
}

impl PersistedThread {
    fn from_live(
        id: &str,
        title: &str,
        updated_order: u64,
        conv: &Conversation,
        history: &[Message],
    ) -> Self {
        let transcript = conv
            .items
            .iter()
            .filter_map(|item| match item {
                Item::You { text, context, .. } => Some(PersistedTranscriptItem::You {
                    text: text.clone(),
                    context: context.clone(),
                }),
                Item::Reply(text) => Some(PersistedTranscriptItem::Reply { text: text.clone() }),
                _ => None,
            })
            .collect();
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            updated_order,
            harness_run_id: conv.harness_run_id.clone(),
            harness_turn: conv.harness_turn,
            history: history.to_vec(),
            transcript,
        }
    }

    fn to_json(&self) -> Result<Value, String> {
        let history_val = serde_json::to_value(&self.history)
            .map_err(|e| format!("could not encode thread history: {e}"))?;
        let transcript_val: Vec<Value> = self
            .transcript
            .iter()
            .map(PersistedTranscriptItem::to_json)
            .collect();
        Ok(json!({
            "id": self.id,
            "title": self.title,
            "updated_order": self.updated_order,
            "harness_run_id": self.harness_run_id,
            "harness_turn": self.harness_turn,
            "history": history_val,
            "transcript": transcript_val,
        }))
    }

    fn from_json(v: &Value) -> Result<Self, String> {
        let id = v["id"]
            .as_str()
            .ok_or_else(|| "persisted thread missing id".to_owned())?
            .to_owned();
        let title = v["title"]
            .as_str()
            .unwrap_or(DEFAULT_MAIN_THREAD_TITLE)
            .to_owned();
        let updated_order = v["updated_order"].as_u64().unwrap_or(1);
        let harness_run_id = v["harness_run_id"].as_str().unwrap_or_default().to_owned();
        let harness_turn = u32::try_from(v["harness_turn"].as_u64().unwrap_or(0)).unwrap_or(0);
        let history: Vec<Message> = serde_json::from_value(v["history"].clone())
            .map_err(|e| format!("invalid persisted thread history: {e}"))?;
        let transcript = v["transcript"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(PersistedTranscriptItem::from_json)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            id,
            title,
            updated_order,
            harness_run_id,
            harness_turn,
            history,
            transcript,
        })
    }

    fn into_live(self, template: &Conversation) -> DesignThread {
        let mut thread = DesignThread::blank(self.id, self.title, template, self.updated_order);
        if !self.harness_run_id.trim().is_empty() {
            thread.conversation.harness_run_id = self.harness_run_id;
        }
        thread.conversation.harness_turn = self.harness_turn;
        for item in self.transcript {
            match item {
                PersistedTranscriptItem::You { text, context } => {
                    thread.conversation.push(Item::You {
                        text,
                        context,
                        attachments: Vec::new(),
                        snapshots: Vec::new(),
                    });
                }
                PersistedTranscriptItem::Reply { text } => {
                    thread.conversation.push(Item::Reply(text));
                }
            }
        }
        thread.history = self.history;
        thread
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PersistedProjectThreads {
    format: u32,
    project_key: String,
    active_thread_id: String,
    threads: Vec<PersistedThread>,
}

fn project_threads_path(dir: &Path, project_key: &str) -> PathBuf {
    // Deterministic 64-bit FNV-1a digest for safe flat filenames without extra deps.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    dir.join("assistant-threads")
        .join(format!("{hash:016x}.json"))
}

fn save_persisted_project(
    dir: &Path,
    payload: &PersistedProjectThreads,
) -> Result<PathBuf, String> {
    let path = project_threads_path(dir, &payload.project_key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create thread store folder: {e}"))?;
    }
    let mut encoded_threads = Vec::with_capacity(payload.threads.len());
    for thread in &payload.threads {
        encoded_threads.push(thread.to_json()?);
    }
    let root = json!({
        "format": payload.format,
        "project_key": payload.project_key,
        "active_thread_id": payload.active_thread_id,
        "threads": encoded_threads,
    });
    let bytes = serde_json::to_vec_pretty(&root)
        .map_err(|e| format!("could not encode assistant threads: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("could not write assistant threads: {e}"))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("could not commit assistant threads file: {e}"))?;
    Ok(path)
}

fn load_persisted_project(
    dir: &Path,
    project_key: &str,
) -> Result<Option<PersistedProjectThreads>, String> {
    let path = project_threads_path(dir, project_key);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not read assistant threads metadata: {err}")),
    };
    if meta.len() > MAX_PERSIST_BYTES {
        return Err(format!(
            "assistant threads file exceeded {} bytes",
            MAX_PERSIST_BYTES
        ));
    }
    let bytes =
        std::fs::read(&path).map_err(|e| format!("could not read assistant threads file: {e}"))?;
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("invalid assistant threads JSON: {e}"))?;
    let format = u32::try_from(root["format"].as_u64().unwrap_or(0)).unwrap_or(0);
    if format != PERSIST_FORMAT {
        return Ok(None);
    }
    let stored_key = root["project_key"]
        .as_str()
        .unwrap_or(project_key)
        .to_owned();
    let active_thread_id = root["active_thread_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut threads = Vec::new();
    if let Some(arr) = root["threads"].as_array() {
        for item in arr {
            threads.push(PersistedThread::from_json(item)?);
        }
    }
    Ok(Some(PersistedProjectThreads {
        format,
        project_key: stored_key,
        active_thread_id,
        threads,
    }))
}

// ---------------------------------------------------------------------------
// Zero-Pollution Ephemeral `"Quick Ask / Help"` Mode

/// One grounded offline help article hit pre-injected into Quick Ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpSnippet {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub excerpt: String,
}

/// Immutable read-only digest of the open project injected into Quick Ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDigest {
    pub window_context: String,
    pub revision: u64,
    pub copper_layers: usize,
    pub instance_count: usize,
    pub placed_count: usize,
    pub net_count: usize,
    pub track_count: usize,
    pub via_count: usize,
    pub top_issues: Vec<String>,
}

impl ProjectDigest {
    pub fn to_prompt_block(&self) -> String {
        let mut out = String::from("<project_digest read_only=\"true\">\n");
        if !self.window_context.trim().is_empty() {
            out.push_str(&format!("Window: {}\n", self.window_context.trim()));
        }
        out.push_str(&format!(
            "Board: {} copper layers · {} instances ({} placed) · {} nets · {} tracks · {} vias · rev {}\n",
            self.copper_layers,
            self.instance_count,
            self.placed_count,
            self.net_count,
            self.track_count,
            self.via_count,
            self.revision,
        ));
        if self.top_issues.is_empty() {
            out.push_str("Top issues: none reported.\n");
        } else {
            out.push_str("Top issues:\n");
            for issue in &self.top_issues {
                out.push_str(&format!("- {issue}\n"));
            }
        }
        out.push_str("</project_digest>");
        out
    }
}

/// One ephemeral Quick Ask Q&A turn (never enters Design `history`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickAskEntry {
    pub id: u64,
    pub question: String,
    pub answer: String,
    pub help_topics: Vec<(String, String)>,
    pub error: Option<String>,
    pub pending: bool,
}

/// Isolated ephemeral state for `"Quick Ask / Help"` mode.
#[derive(Debug, Default)]
pub struct QuickAskState {
    pub composer: String,
    pub entries: Vec<QuickAskEntry>,
    pub running: bool,
    pub summarizing: bool,
    next_id: u64,
}

/// Return the longest valid UTF-8 prefix of `s` whose byte length is at most `max_bytes`.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx.saturating_add(ch.len_utf8());
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

impl QuickAskState {
    pub fn push_question(&mut self, question: String, help_topics: Vec<(String, String)>) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.push(QuickAskEntry {
            id,
            question,
            answer: String::new(),
            help_topics,
            error: None,
            pending: true,
        });
        if self.entries.len() > MAX_QUICK_ASK_TURNS {
            let drop_n = self.entries.len() - MAX_QUICK_ASK_TURNS;
            self.entries.drain(..drop_n);
        }
        self.running = true;
        id
    }

    pub fn append_delta(&mut self, delta: &str) {
        if let Some(last) = self.entries.last_mut()
            && last.pending
        {
            last.answer.push_str(delta);
        }
    }

    pub fn finish(&mut self, answer: String, error: Option<String>) {
        if let Some(last) = self.entries.last_mut()
            && last.pending
        {
            if !answer.trim().is_empty() {
                last.answer = answer;
            }
            last.error = error;
            last.pending = false;
        }
        self.running = false;
    }

    pub fn entry(&self, id: u64) -> Option<&QuickAskEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.running = false;
        self.summarizing = false;
    }

    /// Completed, error-free entries with non-empty question and answer text.
    pub fn completed_entries(&self) -> impl DoubleEndedIterator<Item = &QuickAskEntry> {
        self.entries.iter().filter(|e| {
            !e.pending
                && e.error.is_none()
                && !e.question.trim().is_empty()
                && !e.answer.trim().is_empty()
        })
    }

    /// Whether at least one completed, error-free Quick Ask turn exists.
    pub fn has_completed_entries(&self) -> bool {
        self.completed_entries().next().is_some()
    }

    /// Select the most recent completed `(question, answer)` pairs capped by
    /// [`MAX_QUICK_ASK_PRIOR_TURNS`] and [`MAX_QUICK_ASK_PRIOR_BYTES`], in
    /// chronological order (oldest → newest).
    fn recent_completed_pairs(&self) -> Vec<(String, String)> {
        let mut selected: Vec<(String, String)> = Vec::new();
        let mut used_bytes = 0usize;

        for entry in self
            .completed_entries()
            .rev()
            .take(MAX_QUICK_ASK_PRIOR_TURNS)
        {
            let q = entry.question.trim();
            let a = entry.answer.trim();
            let pair_bytes = q.len().saturating_add(a.len());
            if used_bytes.saturating_add(pair_bytes) <= MAX_QUICK_ASK_PRIOR_BYTES {
                selected.push((q.to_owned(), a.to_owned()));
                used_bytes = used_bytes.saturating_add(pair_bytes);
            } else if selected.is_empty() {
                // Single latest turn alone exceeds budget: include a safely truncated slice
                // within the byte cap so multi-turn continuity still works.
                let q_cap = (MAX_QUICK_ASK_PRIOR_BYTES / 4).min(q.len());
                let q_slice = truncate_utf8_bytes(q, q_cap);
                let a_cap = MAX_QUICK_ASK_PRIOR_BYTES.saturating_sub(q_slice.len());
                let a_slice = truncate_utf8_bytes(a, a_cap);
                if !q_slice.is_empty() && !a_slice.is_empty() {
                    selected.push((q_slice.to_owned(), a_slice.to_owned()));
                }
                break;
            } else {
                break;
            }
        }

        selected.reverse();
        selected
    }

    /// Clean `(Role::User, Role::Assistant)` message pairs from completed,
    /// error-free Quick Ask turns for multi-turn continuity.
    ///
    /// Capped at [`MAX_QUICK_ASK_PRIOR_TURNS`] (`12`) turns and
    /// [`MAX_QUICK_ASK_PRIOR_BYTES`] (`12 KiB`), and never re-sends old
    /// `<offline_help_hits>` or stale `<project_digest>` XML blocks.
    pub fn prior_messages(&self) -> Vec<Message> {
        let pairs = self.recent_completed_pairs();
        let mut messages = Vec::with_capacity(pairs.len().saturating_mul(2));
        for (question, answer) in pairs {
            messages.push(Message {
                role: Role::User,
                content: vec![Part::text(question)],
            });
            messages.push(Message {
                role: Role::Assistant,
                content: vec![Part::text(answer)],
            });
        }
        messages
    }

    /// If there is exactly one completed, error-free entry and its answer is
    /// short (`<= QUICK_ASK_DIRECT_HANDOFF_MAX_CHARS`), return its direct
    /// handoff prompt so `"Summarize & Transfer →"` completes with zero wait.
    pub fn single_short_handoff(&self) -> Option<String> {
        let mut completed = self.completed_entries();
        let first = completed.next()?;
        if completed.next().is_some() {
            return None;
        }
        if first.answer.chars().count() <= QUICK_ASK_DIRECT_HANDOFF_MAX_CHARS {
            Some(Self::handoff_prompt(first))
        } else {
            None
        }
    }

    /// Format completed Quick Ask turns into a clean transcript prompt for the
    /// 1-shot distillation call (`QUICK_ASK_SUMMARIZE_SYSTEM_PROMPT`).
    pub fn build_summarize_prompt(&self) -> Option<String> {
        let pairs = self.recent_completed_pairs();
        if pairs.is_empty() {
            return None;
        }
        let mut out = String::from(
            "Distill this Quick Ask conversation into a concise engineering handoff prompt (<= 120 words) for Design Chat:\n",
        );
        for (idx, (question, answer)) in pairs.iter().enumerate() {
            out.push_str(&format!(
                "\nTurn {}:\nEngineer: {}\nAssistant: {}\n",
                idx + 1,
                question,
                answer
            ));
        }
        Some(out)
    }

    /// Deterministic offline/fallback handoff summary combining prior topic
    /// anchors with the latest completed conclusion if LLM distillation fails.
    pub fn deterministic_handoff_summary(&self) -> String {
        let completed: Vec<&QuickAskEntry> = self.completed_entries().collect();
        let Some((&latest, earlier)) = completed.split_last() else {
            return String::new();
        };
        if earlier.is_empty() {
            return Self::handoff_prompt(latest);
        }
        let mut out = String::from("Summary from Quick Ask:\nPrior topics:\n");
        let topic_start = earlier.len().saturating_sub(4);
        for entry in &earlier[topic_start..] {
            let line = entry.question.lines().next().unwrap_or_default().trim();
            let mut anchor: String = line.chars().take(80).collect();
            if line.chars().count() > 80 {
                anchor.push('…');
            }
            if !anchor.is_empty() {
                out.push_str(&format!("- {anchor}\n"));
            }
        }
        let latest_q = latest.question.trim();
        let answer_trimmed = latest.answer.trim();
        let mut excerpt: String = answer_trimmed.chars().take(480).collect();
        if answer_trimmed.chars().count() > 480 {
            excerpt.push('…');
        }
        out.push_str(&format!(
            "Latest question: {latest_q}\nConclusion: {excerpt}\nPlease help apply this to the current design."
        ));
        out
    }

    /// Build a clean, grounded handoff prompt when the user clicks
    /// `"Continue in Design Chat →"` on a Quick Ask answer.
    pub fn handoff_prompt(entry: &QuickAskEntry) -> String {
        let excerpt: String = entry.answer.trim().chars().take(480).collect();
        if excerpt.is_empty() {
            entry.question.clone()
        } else {
            format!(
                "Follow up from Quick Ask:\nQuestion: {}\nSummary: {}\nPlease help apply this to the current design.",
                entry.question.trim(),
                excerpt
            )
        }
    }
}

/// Build an immutable read-only [`ProjectDigest`] from `engine` without mutating
/// or opening any undo turn.
pub fn build_project_digest(engine: &Engine, window_context: &str) -> ProjectDigest {
    let project = engine.project();
    let placed_ids: HashSet<sparksmith_core::Id> =
        project.placements.iter().map(|p| p.instance).collect();
    let placed_count = project
        .instances
        .iter()
        .filter(|inst| placed_ids.contains(&inst.id))
        .count();
    let top_issues = match sparksmith_core::issues::report(
        project,
        &sparksmith_core::library::Drafts::default(),
        &sparksmith_core::issues::IssueScope::All,
        engine.check_settings(),
    ) {
        Ok(rep) => rep
            .rows
            .into_iter()
            .take(QUICK_ASK_DIGEST_ISSUES)
            .map(|row| format!("[{:?}] {}", row.severity, row.title))
            .collect(),
        Err(_) => Vec::new(),
    };
    ProjectDigest {
        window_context: window_context.to_owned(),
        revision: engine.revision(),
        copper_layers: project.stackup.copper.len(),
        instance_count: project.instances.len(),
        placed_count,
        net_count: project.nets.len(),
        track_count: project.tracks.len(),
        via_count: project.vias.len(),
        top_issues,
    }
}

/// Search the shipped offline help index (`Audience::People`) for the top
/// `limit` articles matching `query`.
pub fn search_offline_help(engine: &Engine, query: &str, limit: usize) -> Vec<HelpSnippet> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let Some(context) = engine.context() else {
        return Vec::new();
    };
    let Ok(index) = context.help() else {
        return Vec::new();
    };
    let Ok(search) = Search::new(index, None) else {
        return Vec::new();
    };
    let found = search.search(trimmed, Audience::People, &[], limit);
    let ids = if !found.hits.is_empty() {
        found.hits
    } else {
        found.nearest
    };
    ids.into_iter()
        .take(limit)
        .filter_map(|id| index.get(&id))
        .map(snippet_from_entry)
        .collect()
}

fn snippet_from_entry(entry: &HelpEntry) -> HelpSnippet {
    let mut text = String::new();
    for block in &entry.body {
        if text.len() >= 360 {
            break;
        }
        match block {
            Block::Paragraph(inlines) | Block::Note(inlines) => {
                append_inlines(&mut text, inlines);
                text.push('\n');
            }
            Block::List(items) => {
                for row in items.iter().take(4) {
                    text.push_str("- ");
                    append_inlines(&mut text, row);
                    text.push('\n');
                }
            }
            Block::Table(_) | Block::Image { .. } | Block::Example(_) => {}
        }
    }
    let excerpt: String = text.trim().chars().take(360).collect();
    HelpSnippet {
        id: entry.id.to_string(),
        title: entry.title.clone(),
        summary: entry.summary.clone(),
        excerpt,
    }
}

fn append_inlines(out: &mut String, inlines: &[Inline]) {
    for item in inlines {
        match item {
            Inline::Text(t) => out.push_str(t),
            Inline::Reference(id) => out.push_str(&id.to_string()),
            Inline::Key(id) => {
                out.push('`');
                out.push_str(id.name());
                out.push('`');
            }
        }
    }
}

/// Assemble the single-turn grounded user prompt sent to `AgentRole::QuickAsk`.
pub fn build_quick_ask_prompt(
    question: &str,
    digest: &ProjectDigest,
    help_hits: &[HelpSnippet],
) -> String {
    let mut out = String::new();
    if !help_hits.is_empty() {
        out.push_str("<offline_help_hits>\n");
        for hit in help_hits {
            out.push_str(&format!("## {} (`{}`)\n", hit.title, hit.id));
            if !hit.summary.trim().is_empty() {
                out.push_str(hit.summary.trim());
                out.push('\n');
            }
            if !hit.excerpt.trim().is_empty() {
                out.push_str(hit.excerpt.trim());
                out.push('\n');
            }
        }
        out.push_str("</offline_help_hits>\n\n");
    }
    out.push_str(&digest.to_prompt_block());
    out.push_str("\n\nQuestion: ");
    out.push_str(question.trim());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![Part::text(text)],
        }
    }

    struct Harness {
        ws: ProjectThreadWorkspace,
        conv: Conversation,
        history: Vec<Message>,
        notes: Vec<String>,
        runs: Vec<RunDone>,
        expanded: HashSet<usize>,
        expanded_groups: HashSet<usize>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                ws: ProjectThreadWorkspace::default(),
                conv: Conversation::default(),
                history: Vec::new(),
                notes: Vec::new(),
                runs: Vec::new(),
                expanded: HashSet::new(),
                expanded_groups: HashSet::new(),
            }
        }

        fn create_and_switch(&mut self, title: Option<&str>) -> String {
            self.ws.create_and_switch(
                ActiveThreadSlot {
                    conversation: &mut self.conv,
                    history: &mut self.history,
                    notes: &mut self.notes,
                    runs: &mut self.runs,
                    expanded: &mut self.expanded,
                    expanded_groups: &mut self.expanded_groups,
                },
                title,
            )
        }

        fn switch_to(&mut self, id: &str) -> bool {
            self.ws.switch_to(
                id,
                ActiveThreadSlot {
                    conversation: &mut self.conv,
                    history: &mut self.history,
                    notes: &mut self.notes,
                    runs: &mut self.runs,
                    expanded: &mut self.expanded,
                    expanded_groups: &mut self.expanded_groups,
                },
            )
        }

        fn delete(&mut self, id: &str) -> bool {
            self.ws.delete(
                id,
                ActiveThreadSlot {
                    conversation: &mut self.conv,
                    history: &mut self.history,
                    notes: &mut self.notes,
                    runs: &mut self.runs,
                    expanded: &mut self.expanded,
                    expanded_groups: &mut self.expanded_groups,
                },
            )
        }

        fn switch_project(&mut self, key: &str, dir: Option<&Path>) {
            self.ws.switch_project(
                key.to_owned(),
                ActiveThreadSlot {
                    conversation: &mut self.conv,
                    history: &mut self.history,
                    notes: &mut self.notes,
                    runs: &mut self.runs,
                    expanded: &mut self.expanded,
                    expanded_groups: &mut self.expanded_groups,
                },
                dir,
            );
        }

        fn load_from_disk(&mut self, dir: &Path, key: &str) -> Result<bool, String> {
            self.ws.load_project_from_disk(
                dir,
                key,
                ActiveThreadSlot {
                    conversation: &mut self.conv,
                    history: &mut self.history,
                    notes: &mut self.notes,
                    runs: &mut self.runs,
                    expanded: &mut self.expanded,
                    expanded_groups: &mut self.expanded_groups,
                },
            )
        }
    }

    #[test]
    fn multi_thread_switching_preserves_exact_history_and_isolates_threads() {
        let mut h = Harness::new();
        let main_id = h.ws.active_thread_id().to_owned();
        h.history
            .push(msg(Role::User, "Design a 4-layer USB-C board."));
        h.history.push(msg(Role::Assistant, "Placed U1 and J1."));
        let main_history_snapshot = h.history.clone();

        // Create a second thread — must start empty with zero cross-thread bleed.
        let t2 = h.create_and_switch(Some("Power Tree"));
        assert_eq!(h.ws.active_thread_title(), "Power Tree");
        assert!(h.history.is_empty());
        h.history.push(msg(Role::User, "Check 3.3V buck ripple."));
        let t2_snapshot = h.history.clone();

        // Rename & verify summaries.
        assert!(h.ws.rename(&t2, "Buck Supply Review"));
        assert_eq!(h.ws.active_thread_title(), "Buck Supply Review");
        assert_eq!(h.ws.thread_count(), 2);

        // Switch back to Main Design — exact untouched history restored (100% KV-cache!).
        assert!(h.switch_to(&main_id));
        assert_eq!(h.history, main_history_snapshot);

        // Switch back to t2 — exact untouched history restored.
        assert!(h.switch_to(&t2));
        assert_eq!(h.history, t2_snapshot);

        // Delete active t2 -> cleanly activates main_id with exact history.
        assert!(h.delete(&t2));
        assert_eq!(h.ws.active_thread_id(), main_id);
        assert_eq!(h.history, main_history_snapshot);
        assert_eq!(h.ws.thread_count(), 1);
    }

    #[test]
    fn project_switching_and_disk_persistence_round_trip_preserve_exact_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = std::env::temp_dir().join(format!(
            "sparksmith-track6-threads-{}",
            sparksmith_assist::model::new_harness_run_id()
        ));
        std::fs::create_dir_all(&tmp)?;

        let mut h = Harness::new();
        h.switch_project("/projects/alpha.sparksmith", Some(&tmp));
        h.history.push(msg(Role::User, "Alpha step 1"));
        h.history.push(msg(Role::Assistant, "Alpha reply 1"));
        h.conv.push(Item::You {
            text: "Alpha step 1".into(),
            context: "PCB".into(),
            attachments: Vec::new(),
            snapshots: Vec::new(),
        });
        let alpha_t1_id = h.ws.active_thread_id().to_owned();
        let alpha_t1_hist = h.history.clone();

        let alpha_t2_id = h.create_and_switch(Some("Alpha RF"));
        h.history.push(msg(Role::User, "Tune 50 ohm antenna."));
        let alpha_t2_hist = h.history.clone();

        // Switch to Beta project -> starts fresh, archives Alpha in memory and on disk.
        h.switch_project("/projects/beta.sparksmith", Some(&tmp));
        assert!(h.history.is_empty());
        assert_eq!(h.ws.archived_project_count(), 1);
        h.history.push(msg(Role::User, "Beta schematic"));
        let beta_hist = h.history.clone();

        // Switch back to Alpha -> restores active thread (Alpha RF) AND parked thread (Main).
        h.switch_project("/projects/alpha.sparksmith", Some(&tmp));
        assert_eq!(h.ws.active_thread_id(), alpha_t2_id);
        assert_eq!(h.history, alpha_t2_hist);
        assert!(h.switch_to(&alpha_t1_id));
        assert_eq!(h.history, alpha_t1_hist);

        // Save and cold-load into a brand new workspace from disk.
        let saved_path = h.ws.save_current_project(&tmp, &h.conv, &h.history)?;
        assert!(saved_path.exists());

        let mut cold = Harness::new();
        let loaded = cold.load_from_disk(&tmp, "/projects/alpha.sparksmith")?;
        assert!(loaded);
        assert_eq!(cold.ws.active_thread_id(), alpha_t1_id);
        assert_eq!(cold.history, alpha_t1_hist);
        assert!(cold.switch_to(&alpha_t2_id));
        assert_eq!(cold.ws.active_thread_title(), "Alpha RF");
        assert_eq!(cold.history, alpha_t2_hist);

        // Switch back to Beta from in-memory archive still preserves Beta.
        h.switch_project("/projects/beta.sparksmith", Some(&tmp));
        assert_eq!(h.history, beta_hist);

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[test]
    fn untitled_sessions_use_unique_keys_never_persist_and_never_collide()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = std::env::temp_dir().join(format!(
            "sparksmith-untitled-iso-{}",
            sparksmith_assist::model::new_harness_run_id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        // Two brand-new untitled sessions get distinct unique untitled keys.
        let mut first_launch = Harness::new();
        let mut second_launch = Harness::new();
        assert!(first_launch.ws.is_untitled());
        assert!(second_launch.ws.is_untitled());
        assert_ne!(
            first_launch.ws.project_key(),
            second_launch.ws.project_key(),
            "separate untitled sessions must never share a project key"
        );

        // Chat in first untitled session and switch away with a real persist dir:
        // nothing must be written to disk for an untitled document.
        first_launch
            .history
            .push(msg(Role::User, "Secret untitled board notes"));
        first_launch.conv.push(Item::You {
            text: "Secret untitled board notes".into(),
            context: "PCB".into(),
            attachments: Vec::new(),
            snapshots: Vec::new(),
        });
        assert!(
            first_launch
                .ws
                .save_current_project(&tmp, &first_launch.conv, &first_launch.history)
                .is_err(),
            "untitled workspaces must refuse disk persistence"
        );
        first_launch.switch_project("", Some(&tmp));
        assert!(
            first_launch.history.is_empty() && first_launch.conv.items.is_empty(),
            "switching to a new untitled document must start empty"
        );
        let store_dir = tmp.join("assistant-threads");
        let persisted_files = std::fs::read_dir(&store_dir)
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(
            persisted_files, 0,
            "untitled sessions must never write persisted thread files"
        );

        // Even if a legacy `untitled` or `untitled-1` file exists on disk from an older
        // version, switching to a new untitled session must never load it.
        std::fs::create_dir_all(&store_dir)?;
        let legacy_payload = PersistedProjectThreads {
            format: PERSIST_FORMAT,
            project_key: "untitled-1".into(),
            active_thread_id: "t-1".into(),
            threads: vec![PersistedThread {
                id: "t-1".into(),
                title: "Leaked".into(),
                updated_order: 1,
                harness_run_id: "legacy-run".into(),
                harness_turn: 1,
                transcript: vec![PersistedTranscriptItem::Reply {
                    text: "Leaked reply from another project".into(),
                }],
                history: vec![msg(Role::Assistant, "Leaked reply from another project")],
            }],
        };
        let _ = save_persisted_project(&tmp, &legacy_payload)?;
        second_launch.switch_project("", Some(&tmp));
        assert!(second_launch.history.is_empty());
        assert!(second_launch.conv.items.is_empty());
        assert!(!second_launch.load_from_disk(&tmp, "untitled-1")?);

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[test]
    fn saving_untitled_document_migrates_threads_to_saved_path_and_persists()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = std::env::temp_dir().join(format!(
            "sparksmith-untitled-migrate-{}",
            sparksmith_assist::model::new_harness_run_id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        let mut h = Harness::new();
        assert!(h.ws.is_untitled());
        h.history.push(msg(Role::User, "Design a 24V to 5V buck."));
        h.history
            .push(msg(Role::Assistant, "Placed LMR33620 buck stage."));
        h.conv.push(Item::You {
            text: "Design a 24V to 5V buck.".into(),
            context: "Schematic".into(),
            attachments: Vec::new(),
            snapshots: Vec::new(),
        });
        let main_id = h.ws.active_thread_id().to_owned();
        let main_hist = h.history.clone();

        let rf_id = h.create_and_switch(Some("EMI Filter"));
        h.history
            .push(msg(Role::User, "Add common-mode choke on VIN."));
        let rf_hist = h.history.clone();

        // Still untitled -> nothing on disk yet.
        assert!(!tmp.join("assistant-threads").exists());

        // First Save migrates untitled -> /projects/buck.sparksmith without clearing chat.
        let saved_key = "/projects/buck.sparksmith";
        assert!(h.ws.migrate_project_key(
            saved_key.into(),
            &h.conv,
            &h.history,
            Some(&tmp),
        ));
        assert_eq!(h.ws.project_key(), saved_key);
        assert!(!h.ws.is_untitled());
        assert_eq!(h.ws.active_thread_id(), rf_id);
        assert_eq!(h.history, rf_hist);

        // Cold restart opening the saved path restores BOTH threads intact.
        let mut cold = Harness::new();
        cold.switch_project(saved_key, Some(&tmp));
        assert_eq!(cold.ws.active_thread_id(), rf_id);
        assert_eq!(cold.ws.active_thread_title(), "EMI Filter");
        assert_eq!(cold.history, rf_hist);
        assert!(cold.switch_to(&main_id));
        assert_eq!(cold.history, main_hist);

        // Save As to a second path scopes subsequent chat to the new path without
        // mutating the first path's persisted history.
        let save_as_key = "/projects/buck-rev2.sparksmith";
        assert!(h.ws.migrate_project_key(
            save_as_key.into(),
            &h.conv,
            &h.history,
            Some(&tmp),
        ));
        h.history.push(msg(Role::User, "Rev2 only note"));
        let _ = h.ws.save_current_project(&tmp, &h.conv, &h.history)?;

        let mut cold_v1 = Harness::new();
        cold_v1.switch_project(saved_key, Some(&tmp));
        assert_eq!(cold_v1.history, rf_hist);

        let mut cold_v2 = Harness::new();
        cold_v2.switch_project(save_as_key, Some(&tmp));
        assert_eq!(cold_v2.history.len(), rf_hist.len() + 1);

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[test]
    fn quick_ask_digest_and_offline_help_search_are_grounded_and_read_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let rev_before = engine.revision();
        let digest = build_project_digest(&engine, "PCB · Layout");
        assert_eq!(digest.revision, rev_before);
        assert!(digest.copper_layers >= 2);
        assert!(digest.instance_count > 0);

        let hits = search_offline_help(&engine, "autoroute routing clearance", QUICK_ASK_HELP_HITS);
        assert!(
            !hits.is_empty(),
            "expected shipped offline help search to return grounded hits"
        );
        assert!(hits.len() <= QUICK_ASK_HELP_HITS);

        let prompt = build_quick_ask_prompt("How do I fix clearance errors?", &digest, &hits);
        assert!(prompt.contains("<offline_help_hits>"));
        assert!(prompt.contains("<project_digest read_only=\"true\">"));
        assert!(prompt.contains("How do I fix clearance errors?"));
        assert_eq!(
            engine.revision(),
            rev_before,
            "Quick Ask grounding must never mutate the live engine"
        );
        Ok(())
    }

    fn text_of(message: &Message) -> String {
        message
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    #[test]
    fn quick_ask_prior_messages_preserves_multi_turn_order_and_skips_errors_and_pending() {
        let mut qa = QuickAskState::default();
        assert!(qa.prior_messages().is_empty());
        assert!(!qa.has_completed_entries());

        qa.push_question("Which 24V->3.3V buck is smallest?".into(), Vec::new());
        qa.finish("LMR33620 and TPS562201 are good options.".into(), None);

        // Errored turn must be excluded from prior_messages.
        qa.push_question("Bad network turn".into(), Vec::new());
        qa.finish("partial text".into(), Some("timeout".into()));

        qa.push_question("Compare quiescent current".into(), Vec::new());
        qa.finish(
            "LMR33620 is 24 uA typical; TPS562201 is ~150 uA.".into(),
            None,
        );

        // In-flight pending turn must be excluded from prior_messages.
        qa.push_question("Can I lock just its rotation?".into(), Vec::new());
        qa.append_delta("Yes, partial streaming...");

        let prior = qa.prior_messages();
        assert_eq!(prior.len(), 4);
        assert_eq!(prior[0].role, Role::User);
        assert_eq!(text_of(&prior[0]), "Which 24V->3.3V buck is smallest?");
        assert_eq!(prior[1].role, Role::Assistant);
        assert_eq!(
            text_of(&prior[1]),
            "LMR33620 and TPS562201 are good options."
        );
        assert_eq!(prior[2].role, Role::User);
        assert_eq!(text_of(&prior[2]), "Compare quiescent current");
        assert_eq!(prior[3].role, Role::Assistant);
        assert_eq!(
            text_of(&prior[3]),
            "LMR33620 is 24 uA typical; TPS562201 is ~150 uA."
        );
        for message in &prior {
            let body = text_of(message);
            assert!(!body.contains("<offline_help_hits>"));
            assert!(!body.contains("<project_digest"));
        }
    }

    #[test]
    fn quick_ask_prior_messages_respects_turn_and_byte_budget() {
        // 1. Turn cap: 16 short completed turns -> keeps only the most recent 12 turns (24 messages).
        let mut qa = QuickAskState::default();
        for i in 1..=16 {
            qa.push_question(format!("Question {i}"), Vec::new());
            qa.finish(format!("Answer {i}"), None);
        }
        let prior = qa.prior_messages();
        assert_eq!(prior.len(), MAX_QUICK_ASK_PRIOR_TURNS * 2);
        assert_eq!(text_of(&prior[0]), "Question 5");
        assert_eq!(text_of(&prior[prior.len() - 1]), "Answer 16");

        // 2. Byte budget: 5 large turns of ~4 KiB each -> only most recent fitting turns kept within 12 KiB.
        let mut qa_bytes = QuickAskState::default();
        let big_answer = "A".repeat(4_000);
        for i in 1..=5 {
            qa_bytes.push_question(format!("Big question {i}"), Vec::new());
            qa_bytes.finish(format!("{i}:{big_answer}"), None);
        }
        let prior_bytes = qa_bytes.prior_messages();
        let total_bytes: usize = prior_bytes.iter().map(|m| text_of(m).len()).sum();
        assert!(
            total_bytes <= MAX_QUICK_ASK_PRIOR_BYTES,
            "total prior bytes {total_bytes} exceeded budget {MAX_QUICK_ASK_PRIOR_BYTES}"
        );
        assert_eq!(prior_bytes.len(), 6, "expected 3 most recent ~4KB turns");
        assert_eq!(text_of(&prior_bytes[0]), "Big question 3");
        assert_eq!(text_of(&prior_bytes[4]), "Big question 5");

        // 3. Single oversized UTF-8 turn (> 12 KiB) truncates safely on char boundary within budget.
        let mut qa_single = QuickAskState::default();
        qa_single.push_question("Ω".repeat(2_000), Vec::new());
        qa_single.finish("µ".repeat(8_000), None);
        let prior_single = qa_single.prior_messages();
        assert_eq!(prior_single.len(), 2);
        let single_bytes: usize = prior_single.iter().map(|m| text_of(m).len()).sum();
        assert!(single_bytes <= MAX_QUICK_ASK_PRIOR_BYTES);
    }

    #[test]
    fn quick_ask_build_summarize_prompt_and_deterministic_fallback() {
        let mut qa = QuickAskState::default();
        assert!(qa.build_summarize_prompt().is_none());
        assert!(qa.single_short_handoff().is_none());
        assert!(qa.deterministic_handoff_summary().is_empty());

        // Single short completed turn -> eligible for direct zero-wait handoff.
        qa.push_question("Pick a 3.3V LDO".into(), Vec::new());
        qa.finish("Use AP2112K-3.3 in SOT-23-5 for 600 mA.".into(), None);
        let direct = qa.single_short_handoff();
        assert!(direct.is_some());
        assert!(
            direct
                .as_deref()
                .unwrap_or_default()
                .contains("AP2112K-3.3")
        );

        // Single long completed turn (> 360 chars) -> not eligible for direct shortcut.
        let mut qa_long = QuickAskState::default();
        qa_long.push_question("Explain power sequencing".into(), Vec::new());
        qa_long.finish("X".repeat(QUICK_ASK_DIRECT_HANDOFF_MAX_CHARS + 1), None);
        assert!(qa_long.single_short_handoff().is_none());

        // Multi-turn -> not eligible for direct shortcut; build_summarize_prompt & fallback both include turns.
        qa.push_question("Need 24V input instead".into(), Vec::new());
        qa.finish(
            "Switch to LMR33620ADDAR (24V->3.3V, 2A) with 4.7 uH inductor.".into(),
            None,
        );
        assert!(qa.single_short_handoff().is_none());
        let prompt = qa.build_summarize_prompt().unwrap_or_default();
        assert!(prompt.contains("Turn 1:"));
        assert!(prompt.contains("Pick a 3.3V LDO"));
        assert!(prompt.contains("Turn 2:"));
        assert!(prompt.contains("LMR33620ADDAR"));

        let fallback = qa.deterministic_handoff_summary();
        assert!(fallback.contains("Prior topics:"));
        assert!(fallback.contains("Pick a 3.3V LDO"));
        assert!(fallback.contains("Need 24V input instead"));
        assert!(fallback.contains("LMR33620ADDAR"));

        qa.summarizing = true;
        qa.clear();
        assert!(!qa.summarizing);
        assert!(!qa.running);
        assert!(qa.entries.is_empty());
    }
}
