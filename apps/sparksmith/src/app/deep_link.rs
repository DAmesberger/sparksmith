//! Standardized `sparksmith://` deep-link parser, arrival queue, and deferred
//! post-load spatial jump state (F3).
//!
//! `sparksmith://open/project/...` links delegate directly to the shared
//! [`sparksmith_hub_contract::links::ProjectDeepLink::parse`] contract so Hub
//! and Desktop share one canonical wire grammar (including both legacy
//! `view=pcb` and canonical `view=layout`, `board`, `rev`, `note`, `view=3d`,
//! `z_nm`, `node`, `x_nm`, `y_nm`, and `refdes`).
use sparksmith_assist::project_sync::{
    SyncBoardSlug, SyncEntryName, SyncHash, SyncProjectRef, SyncPublisherSlug,
};
use sparksmith_core::library::generated::GeneratorParams;
pub use sparksmith_hub_contract::links::{DeepLinkView, ProjectDeepLink};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Maximum accepted URI length (bytes) to keep parsing bounded (large enough
/// for Hub generator deep links carrying JSON-encoded `params`).
pub const MAX_DEEP_LINK_LEN: usize = 8192;
const MAX_SEGMENT_LEN: usize = 128;
const MAX_VERSION_LEN: usize = 64;
const MAX_AUTH_PARAM_LEN: usize = 512;
const MAX_GENERATOR_PARAMS_LEN: usize = 4096;
const MAX_GENERATOR_PARAMS_KEYS: usize = 64;

static PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());
static UI: OnceLock<egui::Context> = OnceLock::new();

/// Standardized `sparksmith://` deep-link actions agreed with `sparksmith-hub`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeepLink {
    /// `sparksmith://open/project/{publisher}/{project}[?board={slug}&rev={sha256}&room={room_id}&note={id}&view={layout|pcb|schematic|3d|assembly|bom|general}&x_nm={i64}&y_nm={i64}&z_nm={i64}&node={key}&refdes={U1}]`
    OpenProject {
        project: SyncProjectRef,
        revision: Option<SyncHash>,
        room: Option<String>,
        board: Option<SyncBoardSlug>,
        note: Option<u64>,
        view: Option<DeepLinkView>,
        x_nm: Option<i64>,
        y_nm: Option<i64>,
        z_nm: Option<i64>,
        node: Option<String>,
        refdes: Option<String>,
    },
    /// `sparksmith://remix/project/{publisher}/{project}?rev={sha256}`
    RemixProject {
        project: SyncProjectRef,
        revision: SyncHash,
    },
    /// `sparksmith://open/part/{folder}/{name}[?version={ver}|rev={rev}]`
    OpenPart {
        folder: String,
        name: String,
        version: Option<String>,
    },
    /// `sparksmith://library[?q={query}]`
    OpenLibrary { query: Option<String> },
    /// `sparksmith://library/generate[/{generator}][?generator={g}&preset={p}&params={json}]`
    OpenGenerator {
        generator: Option<String>,
        preset: Option<String>,
        params: GeneratorParams,
    },
    /// `sparksmith://assist/datasheet-to-component[?q={query}]`
    OpenDatasheetWorkflow { query: Option<String> },
    /// `sparksmith://auth/callback?code=...&state=...`
    AuthCallback { code: String, state: String },
}

/// Spatial and review-pin jump target deferred until the requested board and
/// revision finish loading into the window (F3).
///
/// Invalidated automatically if the user cancels the unsaved-changes prompt,
/// the file controller is busy, the read fails, or another document opens and
/// advances the document epoch without loading `awaiting_path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingProjectJump {
    pub label: String,
    pub project: Option<SyncProjectRef>,
    pub board: Option<SyncBoardSlug>,
    pub revision: Option<SyncHash>,
    pub coop_room_note: Option<String>,
    pub awaiting_path: Option<PathBuf>,
    pub requested_file_epoch: Option<u64>,
    pub note: Option<u64>,
    pub view: Option<DeepLinkView>,
    pub x_nm: Option<i64>,
    pub y_nm: Option<i64>,
    pub z_nm: Option<i64>,
    pub node: Option<String>,
    pub refdes: Option<String>,
}

/// Readiness classification of a [`PendingProjectJump`] against the current
/// [`crate::file_ui::FileUi`] state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingJumpPoll {
    /// Still waiting for the Hub download or file read / unsaved prompt.
    Waiting,
    /// The requested file loaded and advanced the document epoch: consume once.
    Ready,
    /// Another document loaded (epoch advanced for a different path): discard.
    Invalidated,
}

impl PendingProjectJump {
    /// Construct a pending open jump for a `sparksmith://open/project/...` link.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_project(
        project: SyncProjectRef,
        board: Option<SyncBoardSlug>,
        revision: Option<SyncHash>,
        note: Option<u64>,
        view: Option<DeepLinkView>,
        x_nm: Option<i64>,
        y_nm: Option<i64>,
        z_nm: Option<i64>,
        node: Option<String>,
        refdes: Option<String>,
    ) -> Self {
        let label = format!(
            "{}/{}",
            project.publisher.as_str(),
            project.project.as_str()
        );
        Self {
            label,
            project: Some(project),
            board,
            revision,
            coop_room_note: None,
            awaiting_path: None,
            requested_file_epoch: None,
            note,
            view,
            x_nm,
            y_nm,
            z_nm,
            node,
            refdes,
        }
    }

    /// Construct a minimal pending open target (no spatial jump) so even plain
    /// Hub opens defer `"Opened ..."` until the file actually loads.
    pub(crate) fn plain(
        label: String,
        project: Option<SyncProjectRef>,
        board: Option<SyncBoardSlug>,
        revision: Option<SyncHash>,
    ) -> Self {
        Self {
            label,
            project,
            board,
            revision,
            coop_room_note: None,
            awaiting_path: None,
            requested_file_epoch: None,
            note: None,
            view: None,
            x_nm: None,
            y_nm: None,
            z_nm: None,
            node: None,
            refdes: None,
        }
    }

    /// Bind this pending jump to a started/prompting file open at `epoch`.
    pub(crate) fn bind_open_request(
        &mut self,
        label: String,
        path: PathBuf,
        epoch: u64,
        resolved_board: Option<SyncBoardSlug>,
        resolved_revision: Option<SyncHash>,
        coop_room_note: Option<String>,
    ) {
        self.label = label;
        if self.board.is_none() {
            self.board = resolved_board;
        }
        if self.revision.is_none() {
            self.revision = resolved_revision;
        }
        self.coop_room_note = coop_room_note;
        self.awaiting_path = Some(path);
        self.requested_file_epoch = Some(epoch);
    }

    /// Whether `path` refers to the file this jump is waiting for.
    pub(crate) fn matches_path(&self, path: &Path) -> bool {
        self.awaiting_path
            .as_deref()
            .is_some_and(|expected| paths_match(expected, path))
    }

    /// Evaluate whether the pending open has completed, is still waiting, or
    /// was invalidated by an unrelated document epoch change.
    pub(crate) fn poll_load_state(
        &self,
        current_epoch: u64,
        current_path: Option<&Path>,
        files_busy: bool,
        files_prompting: bool,
    ) -> PendingJumpPoll {
        let (Some(expected_path), Some(requested_epoch)) =
            (self.awaiting_path.as_deref(), self.requested_file_epoch)
        else {
            return PendingJumpPoll::Waiting;
        };
        if current_epoch <= requested_epoch {
            return PendingJumpPoll::Waiting;
        }
        if files_busy || files_prompting {
            return PendingJumpPoll::Waiting;
        }
        if current_path.is_some_and(|loaded| paths_match(expected_path, loaded)) {
            PendingJumpPoll::Ready
        } else {
            PendingJumpPoll::Invalidated
        }
    }

    /// Format the human-readable detail suffix for the post-load `"Opened ..."` notice.
    pub(crate) fn format_detail_suffix(&self) -> String {
        let mut detail = Vec::new();
        if let Some(note_text) = &self.coop_room_note {
            detail.push(note_text.clone());
        }
        if let Some(board) = &self.board {
            detail.push(format!("board {}", board.as_str()));
        }
        if let Some(view) = self.view {
            detail.push(view.as_str().to_owned());
        }
        if let Some(id) = self.note {
            detail.push(format!("note #{id}"));
        }
        if let Some(node) = &self.node {
            detail.push(node.clone());
        }
        if let Some(refdes) = &self.refdes {
            detail.push(refdes.clone());
        }
        match (self.x_nm, self.y_nm, self.z_nm) {
            (Some(x), Some(y), Some(z)) => detail.push(format!(
                "({:.2}, {:.2}, {:.2}) mm",
                x as f64 / 1_000_000.0,
                y as f64 / 1_000_000.0,
                z as f64 / 1_000_000.0,
            )),
            (Some(x), Some(y), None) => detail.push(format!(
                "({:.2}, {:.2}) mm",
                x as f64 / 1_000_000.0,
                y as f64 / 1_000_000.0,
            )),
            _ => {}
        }
        if detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", detail.join(" · "))
        }
    }
}

pub(crate) fn paths_match(a: &Path, b: &Path) -> bool {
    a == b || sparksmith_io::same_file(a, b)
}

/// Wake `ctx` whenever a deep link arrives while the app is running.
pub fn set_ui(ctx: &egui::Context) {
    let _ = UI.set(ctx.clone());
}

/// Whether `arg` uses the `sparksmith://` URI scheme.
pub fn is_deep_link(arg: &str) -> bool {
    arg.len() >= "sparksmith://".len()
        && arg
            .get(..13)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sparksmith://"))
}

/// Queue a raw `sparksmith://` URI for dispatch on the UI loop.
pub fn enqueue(raw: String) {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(raw);
    if let Some(ctx) = UI.get() {
        ctx.request_repaint();
    }
}

/// Queue any `sparksmith://` URI arguments passed on the command line.
pub fn enqueue_args(args: impl IntoIterator<Item = String>) {
    for arg in args {
        if is_deep_link(&arg) {
            enqueue(arg);
        }
    }
}

/// Whether any deep links are waiting to be dispatched.
pub fn has_pending() -> bool {
    !PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_empty()
}

/// Drain all queued raw deep-link URIs in arrival order.
pub fn take() -> Vec<String> {
    std::mem::take(&mut *PENDING.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Parse and validate a `sparksmith://` URI into a typed [`DeepLink`].
///
/// Project and spatial review-pin links (`sparksmith://open/project/...`)
/// delegate directly to [`ProjectDeepLink::parse`] in `sparksmith-hub-contract`
/// so Hub and Desktop accept the exact same grammar (including `view=pcb` and
/// `view=layout`, `board`, `rev`, `note`, `view=3d`, `z_nm`, `node`, `refdes`).
pub fn parse(raw: &str) -> Result<DeepLink, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty link".into());
    }
    if trimmed.len() > MAX_DEEP_LINK_LEN {
        return Err("link exceeds maximum length".into());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("link contains control characters".into());
    }
    if !is_deep_link(trimmed) {
        return Err("link must start with sparksmith://".into());
    }
    let after_scheme = trimmed
        .get(13..)
        .ok_or_else(|| "link must start with sparksmith://".to_owned())?;
    let without_fragment = after_scheme.split('#').next().unwrap_or(after_scheme);
    let (path_part, query_part) = match without_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (without_fragment, None),
    };
    let path_part = path_part.trim_end_matches('/');
    if path_part.is_empty() {
        return Err("link has no action".into());
    }
    let segments: Vec<&str> = path_part.split('/').collect();
    if segments.iter().any(|s| {
        s.is_empty()
            || *s == "."
            || *s == ".."
            || s.contains('\\')
            || s.contains('@')
            || s.contains(':')
    }) {
        return Err("link path contains invalid segments".into());
    }

    if matches!(segments.as_slice(), ["open", "project", _, _]) {
        let parsed = ProjectDeepLink::parse(trimmed).map_err(|e| e.to_string())?;
        return Ok(DeepLink::OpenProject {
            project: parsed.project,
            revision: parsed.rev,
            room: parsed.room,
            board: parsed.board,
            note: parsed.note,
            view: parsed.view,
            x_nm: parsed.x_nm,
            y_nm: parsed.y_nm,
            z_nm: parsed.z_nm,
            node: parsed.node,
            refdes: parsed.refdes,
        });
    }

    let query = match query_part {
        Some(q) => parse_query(q)?,
        None => Vec::new(),
    };

    match segments.as_slice() {
        ["remix", "project", publisher, project] => {
            let project = parse_project_ref(publisher, project)?;
            let rev_raw = query_value(&query, "rev")
                .ok_or_else(|| "remix link requires a rev=<sha256> parameter".to_owned())?;
            let revision = parse_hash(rev_raw)?;
            Ok(DeepLink::RemixProject { project, revision })
        }
        ["open", "part", folder, name] => {
            let folder = decode_safe_segment(folder, "folder")?;
            let name = decode_safe_segment(name, "part name")?;
            let version =
                match query_value(&query, "version").or_else(|| query_value(&query, "rev")) {
                    Some(v) => Some(validate_version(v)?),
                    None => None,
                };
            Ok(DeepLink::OpenPart {
                folder,
                name,
                version,
            })
        }
        ["library"] => {
            let q = match query_value(&query, "q").or_else(|| query_value(&query, "query")) {
                Some(raw) => validate_optional_query(raw, "query")?,
                None => None,
            };
            Ok(DeepLink::OpenLibrary { query: q })
        }
        ["library", "generate"] => {
            let generator =
                match query_value(&query, "generator").or_else(|| query_value(&query, "name")) {
                    Some(raw) => Some(decode_safe_segment(raw, "generator")?),
                    None => None,
                };
            let preset = match query_value(&query, "preset") {
                Some(raw) => Some(decode_safe_segment(raw, "preset")?),
                None => None,
            };
            let params = match query_value(&query, "params") {
                Some(raw) => parse_generator_params(raw)?,
                None => GeneratorParams::new(),
            };
            Ok(DeepLink::OpenGenerator {
                generator,
                preset,
                params,
            })
        }
        ["library", "generate", name] => {
            let generator = Some(decode_safe_segment(name, "generator")?);
            let preset = match query_value(&query, "preset") {
                Some(raw) => Some(decode_safe_segment(raw, "preset")?),
                None => None,
            };
            let params = match query_value(&query, "params") {
                Some(raw) => parse_generator_params(raw)?,
                None => GeneratorParams::new(),
            };
            Ok(DeepLink::OpenGenerator {
                generator,
                preset,
                params,
            })
        }
        ["assist", "datasheet-to-component"] => {
            let q = match query_value(&query, "q")
                .or_else(|| query_value(&query, "query"))
                .or_else(|| query_value(&query, "part"))
            {
                Some(raw) => validate_optional_query(raw, "query")?,
                None => None,
            };
            Ok(DeepLink::OpenDatasheetWorkflow { query: q })
        }
        ["auth", "callback"] => {
            let code = query_value(&query, "code")
                .ok_or_else(|| "auth callback link requires a code parameter".to_owned())?;
            let state = query_value(&query, "state")
                .ok_or_else(|| "auth callback link requires a state parameter".to_owned())?;
            let code = validate_auth_param(code, "code")?;
            let state = validate_auth_param(state, "state")?;
            Ok(DeepLink::AuthCallback { code, state })
        }
        _ => Err("unsupported sparksmith:// link".into()),
    }
}

fn parse_project_ref(publisher: &str, project: &str) -> Result<SyncProjectRef, String> {
    let publisher = SyncPublisherSlug::parse(publisher)
        .ok_or_else(|| format!("invalid publisher '{publisher}'"))?;
    let project =
        SyncEntryName::parse(project).ok_or_else(|| format!("invalid project name '{project}'"))?;
    Ok(SyncProjectRef { publisher, project })
}

fn parse_hash(raw: &str) -> Result<SyncHash, String> {
    SyncHash::parse(raw)
        .ok_or_else(|| "revision parameter must be a 64-character SHA-256 hex digest".into())
}

fn decode_safe_segment(raw: &str, label: &str) -> Result<String, String> {
    let decoded =
        percent_decode(raw).ok_or_else(|| format!("invalid percent-encoding in {label}"))?;
    let trimmed = decoded.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_SEGMENT_LEN
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid {label} in link"));
    }
    Ok(trimmed.to_owned())
}

fn validate_version(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_VERSION_LEN || !raw.chars().all(|c| c.is_ascii_graphic()) {
        return Err("invalid version parameter in part link".into());
    }
    Ok(raw.to_owned())
}

fn validate_optional_query(raw: &str, label: &str) -> Result<Option<String>, String> {
    if raw.len() > 256 || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid {label} parameter in link"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

fn parse_generator_params(raw: &str) -> Result<GeneratorParams, String> {
    if raw.len() > MAX_GENERATOR_PARAMS_LEN || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid params parameter in generator link".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(GeneratorParams::new());
    }
    let parsed: GeneratorParams = serde_json::from_str(trimmed)
        .map_err(|_| "params parameter in generator link must be a valid JSON object".to_owned())?;
    if parsed.len() > MAX_GENERATOR_PARAMS_KEYS {
        return Err("generator link has too many parameters".into());
    }
    Ok(parsed)
}

fn validate_auth_param(raw: &str, label: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw.len() > MAX_AUTH_PARAM_LEN
        || !raw.chars().all(|c| c.is_ascii_graphic())
    {
        return Err(format!("invalid {label} parameter in auth callback link"));
    }
    Ok(raw.to_owned())
}

fn parse_query(query: &str) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    if query.is_empty() {
        return Ok(pairs);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| "malformed query parameter in link".to_owned())?;
        let key =
            percent_decode(k).ok_or_else(|| "invalid percent-encoding in query key".to_owned())?;
        let val = percent_decode(v)
            .ok_or_else(|| "invalid percent-encoding in query value".to_owned())?;
        if key.bytes().any(|b| b < 0x20 || b == 0x7f) || val.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err("query parameter contains control characters".into());
        }
        pairs.push((key, val));
    }
    Ok(pairs)
}

fn query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn percent_decode(input: &str) -> Option<String> {
    let mut out = Vec::with_capacity(input.len());
    let mut bytes = input.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                let byte = u8::try_from(hi * 16 + lo).ok()?;
                out.push(byte);
            }
            b'+' => out.push(b' '),
            other => out.push(other),
        }
    }
    String::from_utf8(out).ok()
}
