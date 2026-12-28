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
use sparksmith_assist::model::{DocumentSource, Message, Part, Role};
use sparksmith_core::Engine;
use sparksmith_core::help::{Block, HelpEntry, Inline};
use sparksmith_help_search::{Audience, Search};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
/// Prefix for stable `project.production.project_id` thread store keys.
const PROJECT_ID_KEY_PREFIX: &str = "id:";
/// Persistence file schema version.
const PERSIST_FORMAT: u32 = 1;
/// Marker appended when an oversized tool output or message part is trimmed
/// to stay within [`MAX_PERSIST_BYTES`] on save.
const TRUNCATED_SUFFIX: &str = "… [truncated for saved history size limit]";
/// Replacement text when an inline base64 image is stripped on save to fit
/// within [`MAX_PERSIST_BYTES`].
const OMITTED_IMAGE_NOTE: &str = "[image omitted from saved chat history]";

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

/// Whether `key` is a stable `project_id`-based thread store key (`id:<uuid>`).
#[allow(dead_code)]
pub fn is_project_id_key(key: &str) -> bool {
    key.starts_with(PROJECT_ID_KEY_PREFIX)
}

/// Build the canonical persisted thread workspace key for a project:
/// - Prefers stable `project.production.project_id` (`"id:<uuid>"`) when non-empty,
///   so renaming/moving a file preserves its chats and reusing a path for a new
///   project never inherits an old project's chats (`APP-01-b`).
/// - Falls back to the file path string only when `project_id` is absent/empty.
/// - Returns `None` for unsaved untitled documents (callers allocate a fresh
///   unique `untitled-<uuid>` key).
#[allow(dead_code)]
pub fn project_thread_key(project_id: Option<&str>, path: Option<&Path>) -> Option<String> {
    if let Some(id) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("{PROJECT_ID_KEY_PREFIX}{id}"));
    }
    path.map(|p| p.display().to_string())
        .filter(|s| !s.trim().is_empty())
}

/// Legacy filesystem-path keys that an existing project with a `project_id` may
/// have been persisted under before `APP-01-b` switched primary keying to
/// `project_id`.
#[allow(dead_code)]
pub fn legacy_path_keys(project_id: Option<&str>, path: Option<&Path>) -> Vec<String> {
    if project_id.map(str::trim).is_none_or(str::is_empty) {
        return Vec::new();
    }
    let Some(path) = path else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let raw = path.display().to_string();
    if !raw.trim().is_empty() {
        keys.push(raw);
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        let canon_str = canon.display().to_string();
        if !canon_str.trim().is_empty() && !keys.iter().any(|k| k == &canon_str) {
            keys.push(canon_str);
        }
    }
    keys
}
/// Maximum persisted thread file size read back from and written to disk (8 MiB).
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
    /// User-facing warning from the most recent unreadable thread load or save
    /// failure (for example, a corrupt/oversize file moved to `.corrupt-<ts>.bak`).
    persistence_warning: Option<String>,
    /// True when an unreadable file at the active project key could not be
    /// safely backed up, pausing auto-save for this project so we never overwrite it.
    persistence_read_only: bool,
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
            persistence_warning: None,
            persistence_read_only: false,
        }
    }
}

impl ProjectThreadWorkspace {
    #[cfg(test)]
    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    /// Last non-fatal warning from loading or saving persisted chat history.
    pub fn persistence_warning(&self) -> Option<&str> {
        self.persistence_warning.as_deref()
    }

    /// Dismiss the current persistence status warning banner.
    pub fn clear_persistence_warning(&mut self) {
        self.persistence_warning = None;
    }

    /// Whether auto-save is paused for the active project to protect an
    /// unreadable history file that could not be backed up.
    #[allow(dead_code)]
    pub fn is_persistence_read_only(&self) -> bool {
        self.persistence_read_only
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
    #[cfg(test)]
    pub fn switch_project(
        &mut self,
        new_project_key: String,
        slot: ActiveThreadSlot<'_>,
        persist_dir: Option<&Path>,
    ) {
        self.switch_project_with_legacy(new_project_key, &[], slot, persist_dir);
    }

    /// Switch to the project identified by stable `project_id` (preferred) or
    /// filesystem `path` fallback, with automatic one-time migration from any
    /// legacy path-keyed thread file to the `project_id` key (`APP-01-b`).
    #[allow(dead_code)]
    pub fn switch_project_for(
        &mut self,
        project_id: Option<&str>,
        path: Option<&Path>,
        slot: ActiveThreadSlot<'_>,
        persist_dir: Option<&Path>,
    ) {
        let primary = project_thread_key(project_id, path).unwrap_or_default();
        let legacy = legacy_path_keys(project_id, path);
        self.switch_project_with_legacy(primary, &legacy, slot, persist_dir);
    }

    fn switch_project_with_legacy(
        &mut self,
        new_project_key: String,
        legacy_keys: &[String],
        slot: ActiveThreadSlot<'_>,
        persist_dir: Option<&Path>,
    ) {
        let new_key = if new_project_key.trim().is_empty() {
            fresh_untitled_project_key()
        } else {
            new_project_key
        };

        // Persist the outgoing project before archiving it (never persist untitled
        // documents to disk, and never overwrite a read-only unreadable file).
        if let Some(dir) = persist_dir
            && !self.is_untitled()
            && !self.persistence_read_only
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
        self.persistence_read_only = false;
        self.persistence_warning = None;

        // 1. Try restoring from in-memory archive (exact full Conversation + history),
        //    checking primary key first and then any legacy path keys.
        let archived_pos = self
            .archived_projects
            .iter()
            .position(|p| p.project_key == new_key)
            .or_else(|| {
                legacy_keys.iter().find_map(|legacy| {
                    self.archived_projects
                        .iter()
                        .position(|p| p.project_key == *legacy)
                })
            });
        if let Some(pos) = archived_pos
            && let Some(mut restored) = self.archived_projects.remove(pos)
        {
            let migrated_key = restored.project_key != new_key;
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
                if migrated_key
                    && let Some(dir) = persist_dir
                    && !self.is_untitled()
                {
                    let old_legacy_file = project_threads_path(dir, &restored.project_key);
                    if self.save_current_project_or_warn(dir, slot.conversation, slot.history) {
                        let _ = std::fs::remove_file(old_legacy_file);
                    }
                }
                return;
            }
        }

        // 2. Try loading persisted threads from disk if available (never for untitled docs),
        //    with automatic one-time migration from legacy path keys to `project_id` keys
        //    and corrupt/oversize/incompatible file preservation (`APP-03`).
        if let Some(dir) = persist_dir
            && !is_untitled_project_key(&new_key)
        {
            match load_project_with_legacy(dir, &new_key, legacy_keys) {
                LoadWithLegacy::Loaded {
                    payload,
                    migrated_from_legacy_path,
                } if !payload.threads.is_empty() => {
                    let mut slot = slot;
                    self.restore_persisted(payload, &mut slot);
                    if let Some(legacy_file) = migrated_from_legacy_path
                        && self.save_current_project_or_warn(dir, slot.conversation, slot.history)
                    {
                        let _ = std::fs::remove_file(legacy_file);
                    }
                    return;
                }
                LoadWithLegacy::Unreadable { path, reason } => {
                    self.handle_unreadable_load(&path, &reason);
                }
                LoadWithLegacy::Loaded { .. } | LoadWithLegacy::NotFound => {}
            }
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
    /// time (untitled -> `project_id` / path) or saved to a new path (`Save As`),
    /// keeping the live conversation, `history`, and parked threads intact and
    /// non-destructively preserving any pre-existing threads at the target key.
    #[cfg(test)]
    pub fn migrate_project_key(
        &mut self,
        new_project_key: String,
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        self.migrate_project_key_inner(new_project_key, None, active_conv, active_history, persist_dir)
    }

    /// Re-key the active project's threads using stable `project_id` (falling
    /// back to `path` only when `project_id` is absent/empty) after a Save /
    /// FirstSave / Save As. Preserves any existing threads at the target key
    /// and cleans up a superseded same-path legacy file after atomic migration.
    #[allow(dead_code)]
    pub fn migrate_project_identity(
        &mut self,
        project_id: Option<&str>,
        path: Option<&Path>,
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        let Some(next_key) = project_thread_key(project_id, path) else {
            return false;
        };
        let legacy = legacy_path_keys(project_id, path);
        let superseded_legacy = if is_project_id_key(&next_key) {
            legacy.iter().find(|k| *k == &self.project_key).cloned()
        } else {
            None
        };
        self.migrate_project_key_inner(
            next_key,
            superseded_legacy.as_deref(),
            active_conv,
            active_history,
            persist_dir,
        )
    }

    fn migrate_project_key_inner(
        &mut self,
        new_project_key: String,
        superseded_legacy_key: Option<&str>,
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
        self.persistence_read_only = false;

        // Non-destructive guard: if the destination key already has archived or
        // persisted threads (e.g., Save As over a legacy path), preserve them in
        // `parked_threads` instead of silently destroying them.
        let mut existing_target = Vec::new();
        if let Some(pos) = self
            .archived_projects
            .iter()
            .position(|p| p.project_key == next_key)
            && let Some(restored) = self.archived_projects.remove(pos)
        {
            existing_target = restored.threads;
        } else if let Some(dir) = persist_dir
            && !is_untitled_project_key(&next_key)
        {
            match load_persisted_project_status(dir, &next_key) {
                LoadPersisted::Loaded(loaded) if !loaded.threads.is_empty() => {
                    let mut policy_template = Conversation::default();
                    copy_policy_settings(active_conv, &mut policy_template);
                    existing_target = loaded
                        .threads
                        .into_iter()
                        .map(|p| p.into_live(&policy_template))
                        .collect();
                }
                LoadPersisted::Unreadable { path, reason } => {
                    self.handle_unreadable_load(&path, &reason);
                }
                LoadPersisted::Loaded(_) | LoadPersisted::NotFound => {}
            }
        }
        if !existing_target.is_empty() {
            let existing_ids: HashSet<String> =
                existing_target.iter().map(|t| t.id.clone()).collect();
            let max_existing_seq = existing_target
                .iter()
                .filter_map(|t| t.id.strip_prefix("t-").and_then(|s| s.parse::<u64>().ok()))
                .max()
                .unwrap_or(0);
            self.next_thread_seq = self.next_thread_seq.max(max_existing_seq.saturating_add(1));
            if existing_ids.contains(&self.active_thread_id) {
                let seq = self.next_thread_seq;
                self.next_thread_seq = self.next_thread_seq.saturating_add(1);
                self.active_thread_id = format!("t-{seq}");
            }
            for parked in &mut self.parked_threads {
                if existing_ids.contains(&parked.id) {
                    let seq = self.next_thread_seq;
                    self.next_thread_seq = self.next_thread_seq.saturating_add(1);
                    parked.id = format!("t-{seq}");
                }
            }
            self.parked_threads.extend(existing_target);
            self.enforce_thread_limit();
            self.sync_sequence_counters();
        }

        let has_content = !active_history.is_empty()
            || !active_conv.items.is_empty()
            || !self.parked_threads.is_empty();
        if has_content
            && let Some(dir) = persist_dir
            && !self.is_untitled()
            && self.save_current_project_or_warn(dir, active_conv, active_history)
            && let Some(legacy_key) = superseded_legacy_key
            && !is_untitled_project_key(legacy_key)
        {
            let _ = std::fs::remove_file(project_threads_path(dir, legacy_key));
        }
        true
    }

    /// Switch the workspace to `new_project_key` after the assistant itself opened
    /// another project (`FileChange::Opened` / `FileChange::New` with `own = true`)
    /// while its turn continues:
    /// Non-destructive switch for when the assistant itself opens another
    /// project or starts a new unsaved project (`for_run`, `FileChange::Opened`,
    /// `FileChange::New` with `own = true`), keyed by stable `project_id` with
    /// automatic one-time legacy path migration and unique untitled keys when
    /// both `project_id` and `path` are `None` (`APP-01-a`, `APP-01-b`).
    pub fn assistant_opened_project_for(
        &mut self,
        project_id: Option<&str>,
        path: Option<&Path>,
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        let next_key = project_thread_key(project_id, path)
            .unwrap_or_else(fresh_untitled_project_key);
        let legacy = legacy_path_keys(project_id, path);
        self.assistant_opened_project_with_legacy(
            next_key,
            &legacy,
            active_conv,
            active_history,
            persist_dir,
        )
    }

    fn assistant_opened_project_with_legacy(
        &mut self,
        next_key: String,
        legacy_keys: &[String],
        active_conv: &Conversation,
        active_history: &[Message],
        persist_dir: Option<&Path>,
    ) -> bool {
        if next_key == self.project_key && !is_untitled_project_key(&next_key) {
            return false;
        }

        // 1. Preserve outgoing project A's threads (persist on disk if non-untitled
        //    and not read-only, and archive in memory) without clearing the active
        //    turn's live slot.
        let outgoing_has_active = !active_history.is_empty() || !active_conv.items.is_empty();
        if let Some(dir) = persist_dir
            && !self.is_untitled()
            && !self.persistence_read_only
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

        self.persistence_read_only = false;
        self.persistence_warning = None;

        // 2. Load target project B's existing archived or persisted threads into
        //    `parked_threads` without deleting or overwriting them (checking
        //    legacy path keys on disk/memory for one-time migration).
        let mut migrated_legacy_file: Option<PathBuf> = None;
        let archived_pos = self
            .archived_projects
            .iter()
            .position(|p| p.project_key == next_key)
            .or_else(|| {
                legacy_keys.iter().find_map(|legacy| {
                    self.archived_projects
                        .iter()
                        .position(|p| p.project_key == *legacy)
                })
            });
        let mut target_threads: Vec<DesignThread> = if let Some(pos) = archived_pos
            && let Some(restored) = self.archived_projects.remove(pos)
        {
            if restored.project_key != next_key
                && let Some(dir) = persist_dir
            {
                migrated_legacy_file = Some(project_threads_path(dir, &restored.project_key));
            }
            restored.threads
        } else if let Some(dir) = persist_dir
            && !is_untitled_project_key(&next_key)
        {
            match load_project_with_legacy(dir, &next_key, legacy_keys) {
                LoadWithLegacy::Loaded {
                    payload,
                    migrated_from_legacy_path,
                } if !payload.threads.is_empty() => {
                    migrated_legacy_file = migrated_from_legacy_path;
                    let mut policy_template = Conversation::default();
                    copy_policy_settings(active_conv, &mut policy_template);
                    payload
                        .threads
                        .into_iter()
                        .map(|p| p.into_live(&policy_template))
                        .collect()
                }
                LoadWithLegacy::Unreadable { path, reason } => {
                    self.handle_unreadable_load(&path, &reason);
                    Vec::new()
                }
                LoadWithLegacy::Loaded { .. } | LoadWithLegacy::NotFound => Vec::new(),
            }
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
            && self.save_current_project_or_warn(dir, active_conv, active_history)
            && let Some(legacy_file) = migrated_legacy_file
        {
            let _ = std::fs::remove_file(legacy_file);
        }
        true
    }

    /// Save the current project's threads (active + parked) to `dir` as
    /// atomically written, size-bounded JSON (`<= MAX_PERSIST_BYTES`).
    pub fn save_current_project(
        &self,
        dir: &Path,
        active_conv: &Conversation,
        active_history: &[Message],
    ) -> Result<PathBuf, String> {
        if self.is_untitled() {
            return Err("untitled documents are not persisted to disk".into());
        }
        if self.persistence_read_only {
            return Err(
                "chat history auto-save is paused to preserve an unreadable history file".into(),
            );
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

    /// Save the current project's threads and record any non-untitled save
    /// failure in [`Self::persistence_warning`] so errors are never silent.
    pub fn save_current_project_or_warn(
        &mut self,
        dir: &Path,
        active_conv: &Conversation,
        active_history: &[Message],
    ) -> bool {
        if self.is_untitled() {
            return false;
        }
        match self.save_current_project(dir, active_conv, active_history) {
            Ok(_) => true,
            Err(err) => {
                if !self.persistence_read_only {
                    self.persistence_warning =
                        Some(format!("Could not save assistant chat history: {err}"));
                }
                false
            }
        }
    }

    fn handle_unreadable_load(&mut self, path: &Path, reason: &str) {
        match preserve_unreadable_file(path) {
            Ok(backup) => {
                let name = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| backup.display().to_string());
                self.persistence_read_only = false;
                self.persistence_warning = Some(format!(
                    "Previous assistant chat history could not be loaded ({reason}). The original file was preserved as {name}."
                ));
            }
            Err(backup_err) => {
                self.persistence_read_only = true;
                self.persistence_warning = Some(format!(
                    "Previous assistant chat history could not be loaded ({reason}) and could not be backed up ({backup_err}). Auto-saving chat history is paused for this project to avoid overwriting the file."
                ));
            }
        }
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
        match load_persisted_project_status(dir, &self.project_key) {
            LoadPersisted::NotFound => Ok(false),
            LoadPersisted::Unreadable { reason, .. } => Err(reason),
            LoadPersisted::Loaded(loaded) => {
                if loaded.threads.is_empty() {
                    return Ok(false);
                }
                let mut slot = slot;
                self.restore_persisted(loaded, &mut slot);
                Ok(true)
            }
        }
    }

    fn restore_persisted(
        &mut self,
        mut loaded: PersistedProjectThreads,
        slot: &mut ActiveThreadSlot<'_>,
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
    /// Non-destructive switch for when the assistant itself opens another
    /// project or creates a new unsaved project (`for_run`, `FileChange::Opened`,
    /// `FileChange::New` with `own = true`), keyed by stable `project_id` with
    /// automatic one-time legacy path migration and a fresh unique untitled key
    /// when both `project_id` and `path` are `None` (`APP-01-a`, `APP-01-b`).
    pub fn document_assistant_opened_for(
        &mut self,
        project_id: Option<&str>,
        path: Option<&Path>,
    ) {
        let persist_dir = self.threads_persist_dir();
        let _ = self.threads.assistant_opened_project_for(
            project_id,
            path,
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

enum LoadPersisted {
    NotFound,
    Loaded(PersistedProjectThreads),
    Unreadable { path: PathBuf, reason: String },
}

enum LoadWithLegacy {
    NotFound,
    Loaded {
        payload: PersistedProjectThreads,
        migrated_from_legacy_path: Option<PathBuf>,
    },
    Unreadable {
        path: PathBuf,
        reason: String,
    },
}

fn encode_payload_json(
    payload: &PersistedProjectThreads,
    pretty: bool,
) -> Result<Vec<u8>, String> {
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
    if pretty {
        serde_json::to_vec_pretty(&root)
    } else {
        serde_json::to_vec(&root)
    }
    .map_err(|e| format!("could not encode assistant threads: {e}"))
}

fn truncate_string_with_suffix(text: &mut String, max_body_bytes: usize) -> bool {
    if text.len() <= max_body_bytes {
        return false;
    }
    let prefix = truncate_utf8_bytes(text, max_body_bytes).to_owned();
    text.clear();
    text.push_str(&prefix);
    text.push_str(TRUNCATED_SUFFIX);
    true
}

fn strip_inline_images(payload: &mut PersistedProjectThreads) -> bool {
    let mut changed = false;
    for thread in &mut payload.threads {
        for message in &mut thread.history {
            for part in &mut message.content {
                match part {
                    Part::Image { .. } => {
                        *part = Part::text(OMITTED_IMAGE_NOTE);
                        changed = true;
                    }
                    Part::ToolResult { text, images, .. } if !images.is_empty() => {
                        images.clear();
                        if !text.contains(OMITTED_IMAGE_NOTE) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(OMITTED_IMAGE_NOTE);
                        }
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
    }
    changed
}

fn trim_large_parts(payload: &mut PersistedProjectThreads, max_body_bytes: usize) -> bool {
    let mut changed = false;
    for thread in &mut payload.threads {
        for message in &mut thread.history {
            for part in &mut message.content {
                match part {
                    Part::ToolResult { text, .. } => {
                        changed |= truncate_string_with_suffix(text, max_body_bytes);
                    }
                    Part::Document {
                        source: DocumentSource::Text { text },
                        ..
                    } => {
                        changed |= truncate_string_with_suffix(text, max_body_bytes);
                    }
                    Part::Text { text, replay } => {
                        if truncate_string_with_suffix(text, max_body_bytes) {
                            *replay = None;
                            changed = true;
                        }
                    }
                    Part::Reasoning { text, replay } => {
                        if truncate_string_with_suffix(text, max_body_bytes) {
                            *replay = None;
                            changed = true;
                        }
                    }
                    Part::ToolCall { input, replay, .. } if max_body_bytes <= 1024 => {
                        if input.to_string().len() > max_body_bytes {
                            *input = json!({ "_truncated": true });
                            *replay = None;
                            changed = true;
                        }
                    }
                    Part::Opaque { replay }
                        if max_body_bytes <= 1024
                            && replay.to_string().len() > max_body_bytes =>
                    {
                        *replay = Value::Null;
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        for item in &mut thread.transcript {
            match item {
                PersistedTranscriptItem::You { text, .. }
                | PersistedTranscriptItem::Reply { text } => {
                    changed |= truncate_string_with_suffix(text, max_body_bytes);
                }
            }
        }
    }
    changed
}

/// Serialize `payload` to UTF-8 JSON guaranteed to be `<= max_bytes` so that
/// every file written by [`save_persisted_project`] can always be loaded back
/// by [`load_persisted_project_status`] (`APP-03` / `AUI-8`).
fn shrink_payload_to_fit(
    payload: &PersistedProjectThreads,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let pretty = encode_payload_json(payload, true)?;
    if pretty.len() <= max_bytes {
        return Ok(pretty);
    }
    let compact = encode_payload_json(payload, false)?;
    if compact.len() <= max_bytes {
        return Ok(compact);
    }

    let mut trimmed = payload.clone();

    // 1. Strip inline base64 images first (single largest contributor to oversize files).
    if strip_inline_images(&mut trimmed) {
        let bytes = encode_payload_json(&trimmed, false)?;
        if bytes.len() <= max_bytes {
            return Ok(bytes);
        }
    }

    // 2. Progressively trim oversized tool outputs, attached documents, and text blocks.
    for cap in [4096usize, 1024, 256] {
        if trim_large_parts(&mut trimmed, cap) {
            let bytes = encode_payload_json(&trimmed, false)?;
            if bytes.len() <= max_bytes {
                return Ok(bytes);
            }
        }
    }

    // 3. Prune oldest inactive (parked) threads one by one.
    while trimmed.threads.len() > 1 {
        let Some((oldest_idx, _)) = trimmed
            .threads
            .iter()
            .enumerate()
            .filter(|(_, t)| t.id != trimmed.active_thread_id)
            .min_by_key(|(_, t)| t.updated_order)
        else {
            break;
        };
        let _ = trimmed.threads.remove(oldest_idx);
        let bytes = encode_payload_json(&trimmed, false)?;
        if bytes.len() <= max_bytes {
            return Ok(bytes);
        }
    }

    // 4. Prune oldest history messages and transcript items from the remaining thread.
    while trimmed
        .threads
        .first()
        .is_some_and(|a| !a.history.is_empty() || !a.transcript.is_empty())
    {
        if let Some(active) = trimmed.threads.first_mut() {
            if !active.history.is_empty() {
                let drop_n = (active.history.len() / 2).max(1);
                active.history.drain(..drop_n);
            }
            if !active.transcript.is_empty() {
                let drop_n = (active.transcript.len() / 2).max(1);
                active.transcript.drain(..drop_n);
            }
        }
        let bytes = encode_payload_json(&trimmed, false)?;
        if bytes.len() <= max_bytes {
            return Ok(bytes);
        }
    }

    let final_bytes = encode_payload_json(&trimmed, false)?;
    if final_bytes.len() <= max_bytes {
        Ok(final_bytes)
    } else {
        Err(format!(
            "assistant threads payload ({} bytes) could not fit within {max_bytes} bytes",
            final_bytes.len()
        ))
    }
}

fn save_persisted_project(
    dir: &Path,
    payload: &PersistedProjectThreads,
) -> Result<PathBuf, String> {
    let max_bytes = usize::try_from(MAX_PERSIST_BYTES).unwrap_or(usize::MAX);
    save_persisted_project_bounded(dir, payload, max_bytes)
}

fn save_persisted_project_bounded(
    dir: &Path,
    payload: &PersistedProjectThreads,
    max_bytes: usize,
) -> Result<PathBuf, String> {
    let path = project_threads_path(dir, &payload.project_key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create thread store folder: {e}"))?;
    }
    let bytes = shrink_payload_to_fit(payload, max_bytes)?;
    sparksmith_io::persistence::atomic_write(&path, &bytes)
        .map_err(|e| format!("could not atomically save assistant threads: {e}"))?;
    Ok(path)
}

fn preserve_unreadable_file(path: &Path) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("threads");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut candidate = parent.join(format!("{stem}.corrupt-{ts}.bak"));
    if candidate.exists() {
        let mut found = None;
        for idx in 1..=999u32 {
            let next = parent.join(format!("{stem}.corrupt-{ts}-{idx}.bak"));
            if !next.exists() {
                found = Some(next);
                break;
            }
        }
        candidate = found.ok_or_else(|| "could not allocate unique corrupt backup name".to_owned())?;
    }
    std::fs::rename(path, &candidate)
        .map_err(|e| format!("could not move unreadable file aside: {e}"))?;
    Ok(candidate)
}

fn load_persisted_project_status(dir: &Path, project_key: &str) -> LoadPersisted {
    let path = project_threads_path(dir, project_key);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LoadPersisted::NotFound,
        Err(err) => {
            return LoadPersisted::Unreadable {
                path,
                reason: format!("could not read metadata: {err}"),
            };
        }
    };
    if meta.len() > MAX_PERSIST_BYTES {
        return LoadPersisted::Unreadable {
            path,
            reason: format!(
                "file exceeded {} bytes ({} bytes)",
                MAX_PERSIST_BYTES,
                meta.len()
            ),
        };
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            return LoadPersisted::Unreadable {
                path,
                reason: format!("could not read file: {err}"),
            };
        }
    };
    let root: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(err) => {
            return LoadPersisted::Unreadable {
                path,
                reason: format!("invalid JSON: {err}"),
            };
        }
    };
    let format = u32::try_from(root["format"].as_u64().unwrap_or(0)).unwrap_or(0);
    if format != PERSIST_FORMAT {
        return LoadPersisted::Unreadable {
            path,
            reason: format!("unsupported format v{format} (expected v{PERSIST_FORMAT})"),
        };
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
            match PersistedThread::from_json(item) {
                Ok(t) => threads.push(t),
                Err(reason) => return LoadPersisted::Unreadable { path, reason },
            }
        }
    }
    LoadPersisted::Loaded(PersistedProjectThreads {
        format,
        project_key: stored_key,
        active_thread_id,
        threads,
    })
}

fn load_project_with_legacy(
    dir: &Path,
    primary_key: &str,
    legacy_keys: &[String],
) -> LoadWithLegacy {
    match load_persisted_project_status(dir, primary_key) {
        LoadPersisted::Loaded(payload) => LoadWithLegacy::Loaded {
            payload,
            migrated_from_legacy_path: None,
        },
        LoadPersisted::Unreadable { path, reason } => LoadWithLegacy::Unreadable { path, reason },
        LoadPersisted::NotFound => {
            for legacy in legacy_keys {
                if legacy == primary_key || is_untitled_project_key(legacy) {
                    continue;
                }
                match load_persisted_project_status(dir, legacy) {
                    LoadPersisted::Loaded(mut payload) => {
                        payload.project_key = primary_key.to_owned();
                        return LoadWithLegacy::Loaded {
                            payload,
                            migrated_from_legacy_path: Some(project_threads_path(dir, legacy)),
                        };
                    }
                    LoadPersisted::Unreadable { path, reason } => {
                        return LoadWithLegacy::Unreadable { path, reason };
                    }
                    LoadPersisted::NotFound => {}
                }
            }
            LoadWithLegacy::NotFound
        }
    }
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

    #[test]
    fn stable_project_id_keying_survives_rename_and_prevents_path_reuse_collision()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path_a = dir.path().join("board.sparksmith");
        let path_a_renamed = dir.path().join("board-v2.sparksmith");
        let id_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let id_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

        let mut h = Harness::new();
        h.ws.switch_project_for(
            Some(id_a),
            Some(&path_a),
            ActiveThreadSlot {
                conversation: &mut h.conv,
                history: &mut h.history,
                notes: &mut h.notes,
                runs: &mut h.runs,
                expanded: &mut h.expanded,
                expanded_groups: &mut h.expanded_groups,
            },
            Some(dir.path()),
        );
        assert_eq!(h.ws.project_key(), format!("id:{id_a}"));
        h.history.push(msg(Role::User, "Project A original chat"));
        let expected_a = h.history.clone();
        let _ = h.ws.save_current_project(dir.path(), &h.conv, &h.history)?;

        // Moving/renaming the file keeps the same `project_id`, so cold-loading restores A's chat.
        let mut renamed = Harness::new();
        renamed.ws.switch_project_for(
            Some(id_a),
            Some(&path_a_renamed),
            ActiveThreadSlot {
                conversation: &mut renamed.conv,
                history: &mut renamed.history,
                notes: &mut renamed.notes,
                runs: &mut renamed.runs,
                expanded: &mut renamed.expanded,
                expanded_groups: &mut renamed.expanded_groups,
            },
            Some(dir.path()),
        );
        assert_eq!(renamed.ws.project_key(), format!("id:{id_a}"));
        assert_eq!(renamed.history, expected_a);

        // Creating a new project at the reused path with a distinct `project_id` starts clean.
        let mut reused_path = Harness::new();
        reused_path.ws.switch_project_for(
            Some(id_b),
            Some(&path_a),
            ActiveThreadSlot {
                conversation: &mut reused_path.conv,
                history: &mut reused_path.history,
                notes: &mut reused_path.notes,
                runs: &mut reused_path.runs,
                expanded: &mut reused_path.expanded,
                expanded_groups: &mut reused_path.expanded_groups,
            },
            Some(dir.path()),
        );
        assert_eq!(reused_path.ws.project_key(), format!("id:{id_b}"));
        assert!(
            reused_path.history.is_empty(),
            "new project at a reused path must never inherit the old project's chats"
        );
        Ok(())
    }

    #[test]
    fn legacy_path_key_migrates_once_to_project_id_key_on_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let legacy_path = dir.path().join("legacy-board.sparksmith");
        let legacy_key = legacy_path.display().to_string();
        let id = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let id_key = format!("id:{id}");

        // Seed a legacy path-keyed history file (pre-APP-01-b format).
        let legacy_payload = PersistedProjectThreads {
            format: PERSIST_FORMAT,
            project_key: legacy_key.clone(),
            active_thread_id: "t-1".into(),
            threads: vec![PersistedThread {
                id: "t-1".into(),
                title: "Legacy Power".into(),
                updated_order: 5,
                harness_run_id: "run-legacy".into(),
                harness_turn: 2,
                history: vec![msg(Role::User, "Legacy 5V buck notes")],
                transcript: vec![PersistedTranscriptItem::You {
                    text: "Legacy 5V buck notes".into(),
                    context: "PCB".into(),
                }],
            }],
        };
        let legacy_file = save_persisted_project(dir.path(), &legacy_payload)?;
        assert!(legacy_file.exists());

        // Opening with `project_id` + `legacy_path` migrates the file once to `id:<uuid>`.
        let mut h = Harness::new();
        h.ws.switch_project_for(
            Some(id),
            Some(&legacy_path),
            ActiveThreadSlot {
                conversation: &mut h.conv,
                history: &mut h.history,
                notes: &mut h.notes,
                runs: &mut h.runs,
                expanded: &mut h.expanded,
                expanded_groups: &mut h.expanded_groups,
            },
            Some(dir.path()),
        );
        assert_eq!(h.ws.project_key(), id_key);
        assert_eq!(h.ws.active_thread_title(), "Legacy Power");
        assert_eq!(h.history.len(), 1);
        assert!(project_threads_path(dir.path(), &id_key).exists());
        assert!(
            !legacy_file.exists(),
            "legacy path file must be removed once atomically migrated to project_id key"
        );

        // A future distinct project saved at the same path does not inherit the migrated chat.
        let mut fresh = Harness::new();
        fresh.ws.switch_project_for(
            Some("dddddddd-dddd-4ddd-8ddd-dddddddddddd"),
            Some(&legacy_path),
            ActiveThreadSlot {
                conversation: &mut fresh.conv,
                history: &mut fresh.history,
                notes: &mut fresh.notes,
                runs: &mut fresh.runs,
                expanded: &mut fresh.expanded,
                expanded_groups: &mut fresh.expanded_groups,
            },
            Some(dir.path()),
        );
        assert!(fresh.history.is_empty());
        Ok(())
    }

    #[test]
    fn save_as_migration_does_not_overwrite_existing_target_threads()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let target_key = "/projects/existing-target.sparksmith";

        // Pre-populate saved threads at `target_key`.
        let mut target = Harness::new();
        target.switch_project(target_key, Some(dir.path()));
        target
            .history
            .push(msg(Role::User, "Target project precious thread"));
        let target_tid = target.ws.active_thread_id().to_owned();
        let _ = target
            .ws
            .save_current_project(dir.path(), &target.conv, &target.history)?;

        // Another project migrates onto `target_key` (e.g. Save As over a legacy path):
        // must keep active conversation AND preserve target's existing saved thread!
        let mut src = Harness::new();
        src.history.push(msg(Role::User, "Source unsaved chat"));
        let src_hist = src.history.clone();
        assert!(src.ws.migrate_project_key(
            target_key.to_owned(),
            &src.conv,
            &src.history,
            Some(dir.path()),
        ));
        assert_eq!(src.history, src_hist);
        assert!(src.switch_to(&target_tid));
        assert_eq!(src.history.len(), 1);
        assert_eq!(text_of(&src.history[0]), "Target project precious thread");
        Ok(())
    }

    #[test]
    fn assistant_opened_for_run_new_unsaved_project_isolates_from_outgoing_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let id_a = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
        let path_a = dir.path().join("project-a.sparksmith");

        let mut h = Harness::new();
        h.ws.switch_project_for(
            Some(id_a),
            Some(&path_a),
            ActiveThreadSlot {
                conversation: &mut h.conv,
                history: &mut h.history,
                notes: &mut h.notes,
                runs: &mut h.runs,
                expanded: &mut h.expanded,
                expanded_groups: &mut h.expanded_groups,
            },
            Some(dir.path()),
        );
        h.history.push(msg(Role::User, "Project A only note"));
        let a_snapshot = h.history.clone();
        let _ = h.ws.save_current_project(dir.path(), &h.conv, &h.history)?;

        // Assistant creates a new unsaved project (`for_run` with `project_id = None, path = None`).
        assert!(h.ws.assistant_opened_project_for(
            None,
            None,
            &h.conv,
            &h.history,
            Some(dir.path()),
        ));
        assert!(
            h.ws.is_untitled(),
            "new unsaved project opened by assistant must move to a fresh untitled key"
        );
        assert_ne!(h.ws.project_key(), format!("id:{id_a}"));

        // Further messages in the new project must NOT overwrite Project A's persisted file.
        h.history
            .push(msg(Role::User, "New unsaved project follow-up"));
        assert!(
            h.ws.save_current_project(dir.path(), &h.conv, &h.history)
                .is_err()
        );

        let mut cold_a = Harness::new();
        cold_a.ws.switch_project_for(
            Some(id_a),
            Some(&path_a),
            ActiveThreadSlot {
                conversation: &mut cold_a.conv,
                history: &mut cold_a.history,
                notes: &mut cold_a.notes,
                runs: &mut cold_a.runs,
                expanded: &mut cold_a.expanded,
                expanded_groups: &mut cold_a.expanded_groups,
            },
            Some(dir.path()),
        );
        assert_eq!(cold_a.history, a_snapshot);
        Ok(())
    }

    #[test]
    fn save_persisted_project_enforces_max_persist_bytes_and_round_trips_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let project_key = "id:ffffffff-ffff-4fff-8fff-ffffffffffff".to_owned();

        // Construct a > 8 MiB payload with an inline base64 image + huge tool output + parked thread.
        let huge_image = sparksmith_assist::model::Image {
            media_type: "image/png".into(),
            data: "A".repeat(9 * 1024 * 1024),
        };
        let huge_tool_output = "Z".repeat(512 * 1024);
        let payload = PersistedProjectThreads {
            format: PERSIST_FORMAT,
            project_key: project_key.clone(),
            active_thread_id: "t-2".into(),
            threads: vec![
                PersistedThread {
                    id: "t-1".into(),
                    title: "Old Thread".into(),
                    updated_order: 1,
                    harness_run_id: "run-1".into(),
                    harness_turn: 1,
                    history: vec![Message {
                        role: Role::User,
                        content: vec![
                            Part::text("Old board screenshot"),
                            Part::Image { image: huge_image },
                        ],
                    }],
                    transcript: vec![PersistedTranscriptItem::You {
                        text: "Old board screenshot".into(),
                        context: "PCB".into(),
                    }],
                },
                PersistedThread {
                    id: "t-2".into(),
                    title: "Active Thread".into(),
                    updated_order: 2,
                    harness_run_id: "run-2".into(),
                    harness_turn: 2,
                    history: vec![Message {
                        role: Role::Assistant,
                        content: vec![Part::ToolResult {
                            call_id: "c-1".into(),
                            text: huge_tool_output,
                            error: false,
                            images: Vec::new(),
                        }],
                    }],
                    transcript: vec![PersistedTranscriptItem::Reply {
                        text: "Checked DRC.".into(),
                    }],
                },
            ],
        };

        let saved_path = save_persisted_project(dir.path(), &payload)?;
        let saved_len = std::fs::metadata(&saved_path)?.len();
        assert!(
            saved_len <= MAX_PERSIST_BYTES,
            "saved file ({saved_len} bytes) must never exceed MAX_PERSIST_BYTES ({MAX_PERSIST_BYTES})"
        );
        assert!(
            !saved_path.with_extension("json.tmp").exists(),
            "atomic write must not leave .json.tmp behind"
        );
        match load_persisted_project_status(dir.path(), &project_key) {
            LoadPersisted::Loaded(loaded) => {
                assert_eq!(loaded.project_key, project_key);
                assert!(!loaded.threads.is_empty());
            }
            LoadPersisted::NotFound => return Err("expected saved file to be found".into()),
            LoadPersisted::Unreadable { reason, .. } => {
                return Err(format!("saved file must always reload cleanly: {reason}").into());
            }
        }

        // Tighter bound forces tool-output trimming + oldest thread pruning and still reloads cleanly.
        let tight_key = "id:12345678-1234-4123-8123-1234567890ab".to_owned();
        let mut tight_payload = payload;
        tight_payload.project_key = tight_key.clone();
        let tight_path = save_persisted_project_bounded(dir.path(), &tight_payload, 2048)?;
        let tight_len = std::fs::metadata(&tight_path)?.len();
        assert!(tight_len <= 2048, "expected <= 2048 bytes, got {tight_len}");
        assert!(matches!(
            load_persisted_project_status(dir.path(), &tight_key),
            LoadPersisted::Loaded(_)
        ));
        Ok(())
    }

    #[test]
    fn corrupt_oversize_and_incompatible_files_are_backed_up_and_never_silently_overwritten()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store_dir = dir.path().join("assistant-threads");
        std::fs::create_dir_all(&store_dir)?;

        // 1. Corrupt JSON file: must be moved to `.corrupt-<ts>.bak` with warning,
        //    and subsequent saves must not destroy the backup.
        let corrupt_key = "id:11111111-2222-4333-8444-555555555555";
        let corrupt_path = project_threads_path(dir.path(), corrupt_key);
        let corrupt_bytes = b"{not valid json!!!";
        std::fs::write(&corrupt_path, corrupt_bytes)?;

        let mut h = Harness::new();
        h.switch_project(corrupt_key, Some(dir.path()));
        let warn = h.ws.persistence_warning().unwrap_or_default().to_owned();
        assert!(
            warn.contains("invalid JSON") && warn.contains(".corrupt-"),
            "expected corrupt load warning with backup name, got: {warn}"
        );
        let stem = corrupt_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        let mut backups: Vec<PathBuf> = std::fs::read_dir(&store_dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{stem}.corrupt-")) && n.ends_with(".bak"))
            })
            .collect();
        assert_eq!(backups.len(), 1, "expected exactly one .corrupt-*.bak file");
        let backup_path = backups.remove(0);
        assert_eq!(std::fs::read(&backup_path)?, corrupt_bytes);

        // Saving a fresh chat writes a clean file while leaving the backup intact.
        h.history.push(msg(Role::User, "Fresh chat after recovery"));
        let _ = h.ws.save_current_project(dir.path(), &h.conv, &h.history)?;
        assert_eq!(std::fs::read(&backup_path)?, corrupt_bytes);

        // 2. Incompatible format version (e.g. future format v99): must be backed up, NOT treated as NotFound.
        let future_key = "id:66666666-7777-4888-8999-000000000000";
        let future_path = project_threads_path(dir.path(), future_key);
        let future_bytes = br#"{"format":99,"project_key":"id:66666666-7777-4888-8999-000000000000","threads":[]}"#;
        std::fs::write(&future_path, future_bytes)?;
        h.switch_project(future_key, Some(dir.path()));
        let future_warn = h.ws.persistence_warning().unwrap_or_default().to_owned();
        assert!(
            future_warn.contains("v99") && future_warn.contains(".corrupt-"),
            "expected incompatible format warning, got: {future_warn}"
        );
        let future_stem = future_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        let future_bak_exists = std::fs::read_dir(&store_dir)?
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&format!("{future_stem}.corrupt-")) && n.ends_with(".bak"))
            });
        assert!(
            future_bak_exists,
            "incompatible format file must be backed up rather than silently dropped"
        );

        // 3. Oversize file (> MAX_PERSIST_BYTES): must be backed up with warning.
        let oversize_key = "id:99999999-8888-4777-8666-555555555555";
        let oversize_path = project_threads_path(dir.path(), oversize_key);
        let oversize_file = std::fs::File::create(&oversize_path)?;
        oversize_file.set_len(MAX_PERSIST_BYTES + 1024)?;
        drop(oversize_file);
        h.switch_project(oversize_key, Some(dir.path()));
        let oversize_warn = h.ws.persistence_warning().unwrap_or_default().to_owned();
        assert!(
            oversize_warn.contains("exceeded") && oversize_warn.contains(".corrupt-"),
            "expected oversize warning with backup, got: {oversize_warn}"
        );
        Ok(())
    }
}
