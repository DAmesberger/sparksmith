//! In-app feedback report helpers: deterministic secret redaction + bounding
//! for AI chat logs and context-aware attachment recommendations.
//!
//! Privacy invariants:
//! - Never allows raw API keys, bearer tokens, or auth headers to survive into
//!   serialized chat logs.
//! - Hard-disables all attachment recommendations and auto-checked screenshots
//!   whenever Hub NDA lock (`locked_sovereign`) is active.
//! - Reuses [`crate::reproducer::check_reproducer_upload_allowed`] to gate
//!   anonymized board geometry recommendations.
#![forbid(unsafe_code)]

use crate::reproducer::check_reproducer_upload_allowed;
use serde_json::{Map, Value, json};
use sparksmith_core::fields::{FieldOverride, FieldValue};
use sparksmith_core::model::Project;
use sparksmith_hub_contract::ai::AiPrivacyMode;
use sparksmith_hub_contract::feedback::FeedbackEntryPoint;
use sparksmith_hub_contract::limits::MAX_FEEDBACK_CHAT_LOG_BYTES;
use std::collections::BTreeMap;
use std::path::Path;

const TRUNCATED_MARKER: &str = "[truncated]";
const REDACTED_MARKER: &str = "[REDACTED]";
const REDACTED_KEY_MARKER: &str = "[REDACTED_API_KEY]";
const PATH_PLACEHOLDER: &str = "<PATH>";
const REDACTED_PLACEHOLDER: &str = "<REDACTED>";
const PROJECT_PLACEHOLDER: &str = "<PROJECT>";

/// Lightweight signals extracted from an AI chat turn to guide opt-in
/// attachment recommendations without leaking design data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatTurnSignals {
    pub tool_names: Vec<String>,
    pub tool_error_count: usize,
    pub has_visual_card: bool,
    pub has_placement_card: bool,
    pub has_repair_card: bool,
    pub open_nets: usize,
    pub drc_errors: usize,
    pub erc_errors: usize,
}

/// Deterministic context-aware attachment recommendations shown in the
/// desktop feedback modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachmentRecommendations {
    pub recommend_screenshot: Option<String>,
    pub recommend_chat_log: Option<String>,
    pub recommend_repro: Option<String>,
    pub auto_check_screenshot: bool,
    pub nda_locked: bool,
}

impl AttachmentRecommendations {
    /// True when at least one optional attachment is recommended.
    pub fn any(&self) -> bool {
        self.recommend_screenshot.is_some()
            || self.recommend_chat_log.is_some()
            || self.recommend_repro.is_some()
    }

    /// Collect non-empty recommendation reasons in display order.
    pub fn reasons(&self) -> Vec<&str> {
        [
            self.recommend_chat_log.as_deref(),
            self.recommend_screenshot.as_deref(),
            self.recommend_repro.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

const VISUAL_TOOL_HINTS: &[&str] = &[
    "render",
    "place",
    "autoroute",
    "floorplan",
    "generator",
    "preview",
    "visual",
    "screenshot",
    "snapshot",
    "3d",
];

const ROUTING_TOOL_HINTS: &[&str] = &[
    "pcb.autoroute",
    "layout.autoroute",
    "pcb.place",
    "layout.place",
    "plan.place",
    "pcb.fill",
    "layout.fill",
    "plan.suggest",
    "plan.decide",
    "autoroute",
];

const VISUAL_KEYWORDS: &[&str] = &[
    "overlap",
    "clipped",
    "clipping",
    "blank",
    "glitch",
    "ugly",
    "button",
    "dialog",
    "modal",
    "scroll",
    "render",
    "3d",
    "layout",
    "panel",
    "toolbar",
    "blurry",
    "flicker",
    "misaligned",
    "screenshot",
    "ui",
];

const ROUTING_KEYWORDS: &[&str] = &[
    "trace",
    "detour",
    "via",
    "placement",
    "autoroute",
    "routing",
    "drc",
    "clearance",
    "open net",
    "unrouted",
    "pour",
    "copper fill",
    "diff pair",
];

fn contains_keyword(haystack_lower: &str, keywords: &[&'static str]) -> Option<&'static str> {
    keywords.iter().copied().find(|kw| {
        if kw.len() <= 2 {
            // Avoid false positives like "ui" inside "build" or "3d" inside random hashes.
            haystack_lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == *kw)
        } else {
            haystack_lower.contains(kw)
        }
    })
}

fn matching_tool<'a>(signals: &'a ChatTurnSignals, hints: &[&str]) -> Option<&'a str> {
    signals.tool_names.iter().map(String::as_str).find(|name| {
        let lower = name.to_ascii_lowercase();
        hints.iter().any(|h| lower.contains(h))
    })
}

/// Recommend opt-in attachments based on entry point, AI turn signals, live
/// title/description text, and sovereign/NDA privacy locks.
pub fn recommend_attachments(
    entry_point: FeedbackEntryPoint,
    signals: Option<&ChatTurnSignals>,
    title: &str,
    description: &str,
    has_chat_history: bool,
    privacy_mode: AiPrivacyMode,
    locked_sovereign: bool,
) -> AttachmentRecommendations {
    if locked_sovereign {
        return AttachmentRecommendations {
            recommend_screenshot: None,
            recommend_chat_log: None,
            recommend_repro: None,
            auto_check_screenshot: false,
            nda_locked: true,
        };
    }

    let auto_check_screenshot = matches!(
        entry_point,
        FeedbackEntryPoint::HelpMenu | FeedbackEntryPoint::Shortcut | FeedbackEntryPoint::StatusBar
    );

    let combined_lower = format!(
        "{} {}",
        title.to_ascii_lowercase(),
        description.to_ascii_lowercase()
    );
    let visual_kw = contains_keyword(&combined_lower, VISUAL_KEYWORDS);
    let routing_kw = contains_keyword(&combined_lower, ROUTING_KEYWORDS);

    let is_chat_entry = matches!(
        entry_point,
        FeedbackEntryPoint::AiChatTurn | FeedbackEntryPoint::AiChatHeader
    );

    if !is_chat_entry {
        let recommend_screenshot = if !auto_check_screenshot {
            Some(
                visual_kw
                    .map(|kw| {
                        format!(
                            "Mentioned \"{kw}\" — an annotated screenshot helps reproduce UI issues."
                        )
                    })
                    .unwrap_or_else(|| {
                        "An annotated screenshot helps pinpoint UI or visual issues.".to_owned()
                    }),
            )
        } else {
            None
        };
        let recommend_repro = if routing_kw.is_some()
            && check_reproducer_upload_allowed(privacy_mode, locked_sovereign).is_ok()
        {
            Some(
                "Routing or DRC issue detected — anonymized board geometry helps reproduce it."
                    .to_owned(),
            )
        } else {
            None
        };
        return AttachmentRecommendations {
            recommend_screenshot,
            recommend_chat_log: None,
            recommend_repro,
            auto_check_screenshot,
            nda_locked: false,
        };
    }

    // AI Chat entry points never auto-check screenshot; instead they explain
    // exactly which attachments would help.
    let recommend_chat_log = if has_chat_history {
        let reason = match signals {
            Some(s) if s.tool_error_count > 0 && !s.tool_names.is_empty() => format!(
                "This turn ran {} tool call(s) with {} error(s) — attaching the redacted AI chat log shows what happened.",
                s.tool_names.len(),
                s.tool_error_count
            ),
            Some(s) if !s.tool_names.is_empty() => format!(
                "This turn ran {} tool call(s) — attaching the redacted AI chat log helps reproduce the assistant's steps.",
                s.tool_names.len()
            ),
            _ => {
                "Attaching the redacted AI chat & tool log helps us reproduce this turn.".to_owned()
            }
        };
        Some(reason)
    } else {
        None
    };

    let recommend_screenshot = if let Some(s) = signals {
        if s.has_visual_card {
            Some(
                "This turn produced a visual critique card — an annotated screenshot captures what you see."
                    .to_owned(),
            )
        } else if s.has_placement_card {
            Some(
                "This turn produced a placement picker — an annotated screenshot shows the layout result."
                    .to_owned(),
            )
        } else if let Some(tool) = matching_tool(s, VISUAL_TOOL_HINTS) {
            Some(format!(
                "This turn used `{tool}` — an annotated screenshot captures the rendered result."
            ))
        } else {
            visual_kw.map(|kw| {
                format!(
                    "Your report mentions \"{kw}\" — an annotated screenshot helps pinpoint the visual issue."
                )
            })
        }
    } else {
        visual_kw.map(|kw| {
            format!(
                "Your report mentions \"{kw}\" — an annotated screenshot helps pinpoint the visual issue."
            )
        })
    };

    let repro_allowed = check_reproducer_upload_allowed(privacy_mode, locked_sovereign).is_ok();
    let recommend_repro = if repro_allowed {
        if let Some(s) = signals {
            if let Some(tool) = matching_tool(s, ROUTING_TOOL_HINTS) {
                Some(format!(
                    "This turn ran `{tool}` — anonymized board geometry (no net or part names) helps reproduce it."
                ))
            } else if s.has_repair_card || s.open_nets > 0 || s.drc_errors > 0 {
                let detail = if s.open_nets > 0 && s.drc_errors > 0 {
                    format!(
                        "{} open net(s) and {} DRC error(s)",
                        s.open_nets, s.drc_errors
                    )
                } else if s.open_nets > 0 {
                    format!("{} open net(s)", s.open_nets)
                } else if s.drc_errors > 0 {
                    format!("{} DRC error(s)", s.drc_errors)
                } else {
                    "an autoroute repair card".to_owned()
                };
                Some(format!(
                    "This turn reported {detail} — anonymized board geometry helps reproduce the routing problem."
                ))
            } else {
                routing_kw.map(|kw| {
                    format!(
                        "Your report mentions \"{kw}\" — anonymized board geometry helps reproduce routing/DRC issues."
                    )
                })
            }
        } else {
            routing_kw.map(|kw| {
                format!(
                    "Your report mentions \"{kw}\" — anonymized board geometry helps reproduce routing/DRC issues."
                )
            })
        }
    } else {
        None
    };

    AttachmentRecommendations {
        recommend_screenshot,
        recommend_chat_log,
        recommend_repro,
        auto_check_screenshot: false,
        nda_locked: false,
    }
}

/// Deterministically scrub API keys, bearer tokens, GitHub tokens, URL
/// credentials, email addresses, and sensitive header/env values from
/// free-form text.
pub fn scrub_secrets(input: &str) -> String {
    let mut text = input.to_owned();
    text = scrub_prefixed_tokens(&text, "sk-ant-", 8, REDACTED_KEY_MARKER);
    text = scrub_prefixed_tokens(&text, "sk-", 12, REDACTED_KEY_MARKER);
    text = scrub_prefixed_tokens(&text, "ghp_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "gho_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghu_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghs_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghr_", 12, REDACTED_MARKER);
    text = scrub_bearer(&text);
    for key in ["x-api-key", "authorization", "sparksmith_token"] {
        text = scrub_named_secret(&text, key);
    }
    text = scrub_url_credentials(&text);
    text = scrub_emails(&text);
    text
}

/// Scrub embedded credentials in URLs like `https://user:pass@host/path`.
fn scrub_url_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(rel) = input[i..].find("://") {
            let scheme_end = i + rel;
            let mut scheme_start = scheme_end;
            while scheme_start > i
                && (bytes[scheme_start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[scheme_start - 1], b'+' | b'-' | b'.'))
            {
                scheme_start -= 1;
            }
            let auth_start = scheme_end + 3;
            if scheme_start < scheme_end && auth_start < bytes.len() {
                let mut end = auth_start;
                while end < bytes.len()
                    && !bytes[end].is_ascii_whitespace()
                    && !matches!(
                        bytes[end],
                        b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'<' | b'>'
                    )
                {
                    end += 1;
                }
                let authority_end = bytes[auth_start..end]
                    .iter()
                    .position(|&b| b == b'/' || b == b'?' || b == b'#')
                    .map_or(end, |off| auth_start + off);
                if let Some(at_rel) = bytes[auth_start..authority_end]
                    .iter()
                    .rposition(|&b| b == b'@')
                {
                    let at_idx = auth_start + at_rel;
                    if at_idx > auth_start {
                        out.push_str(&input[i..auth_start]);
                        out.push_str(REDACTED_PLACEHOLDER);
                        out.push_str(&input[at_idx..authority_end]);
                        i = authority_end;
                        continue;
                    }
                }
            }
            let next = auth_start.min(bytes.len());
            out.push_str(&input[i..next]);
            i = next;
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

/// Scrub email addresses (`local@domain.tld`) with `<REDACTED>`.
fn scrub_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied_until = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && i > copied_until {
            let mut start = i;
            while start > copied_until && is_email_local_byte(bytes[start - 1]) {
                start -= 1;
            }
            while start < i && matches!(bytes[start], b'.' | b'-' | b'+') {
                start += 1;
            }
            let mut end = i + 1;
            while end < bytes.len() && is_email_domain_byte(bytes[end]) {
                end += 1;
            }
            while end > i + 1 && matches!(bytes[end - 1], b'.' | b'-') {
                end -= 1;
            }
            let domain = &input[i + 1..end];
            let has_valid_tld = domain.rsplit_once('.').is_some_and(|(host, tld)| {
                !host.is_empty() && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
            });
            let left_ok = start == copied_until
                || !matches!(bytes[start - 1], b'/' | b'\\' | b':')
                    && !bytes[start - 1].is_ascii_alphanumeric();
            if start < i && has_valid_tld && left_ok {
                out.push_str(&input[copied_until..start]);
                out.push_str(REDACTED_PLACEHOLDER);
                copied_until = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[copied_until..]);
    out
}

fn is_path_delim(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'<' | b'>' | b'|'
        )
}

fn trim_trailing_path_punct(slice: &str) -> usize {
    let bytes = slice.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'.' | b':' | b'?' | b'!' | b'\\') {
        end -= 1;
    }
    end
}

const UNIX_PATH_ROOTS: &[&str] = &[
    "/home/",
    "/users/",
    "/results/",
    "/tmp/",
    "/var/",
    "/root/",
    "/opt/",
    "/mnt/",
    "/volumes/",
    "/private/",
    "/workspace/",
    "/workspaces/",
    "/srv/",
    "/data/",
    "/etc/",
    "/run/",
    "/media/",
    "~/",
];

const CAD_FILE_EXTENSIONS: &[&str] = &[
    ".sparksmith-asm.json",
    ".sparksmith",
    ".solidcraft",
    ".kicad_pcb",
    ".kicad_sch",
    ".kicad_pro",
    ".kicad_mod",
    ".kicad_sym",
    ".step",
    ".stp",
    ".glb",
    ".gltf",
    ".gbr",
    ".drl",
    ".sc",
];

/// Scrub absolute Unix/Windows paths, `file://` URIs, and relative CAD file
/// paths with `<PATH>`.
fn scrub_generic_paths(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let lbytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        // 1. `file://...` URI
        if lbytes[i..].starts_with(b"file://") {
            let mut end = i + 7;
            while end < bytes.len() && !is_path_delim(bytes[end]) {
                end += 1;
            }
            let rel = trim_trailing_path_punct(&input[i..end]);
            let end = i + rel.max(7);
            out.push_str(PATH_PLACEHOLDER);
            i = end;
            continue;
        }

        let boundary_before = i == 0
            || !bytes[i - 1].is_ascii_alphanumeric()
                && !matches!(bytes[i - 1], b'_' | b'-' | b'/' | b'\\' | b'.');

        // 2. Unix rooted paths (`/home/...`, `/Users/...`, `/results/...`, `/tmp/...`, `~/...`)
        if boundary_before
            && let Some(root) = UNIX_PATH_ROOTS
                .iter()
                .find(|r| lbytes[i..].starts_with(r.as_bytes()))
        {
            let mut end = i + root.len();
            while end < bytes.len() && !is_path_delim(bytes[end]) {
                end += 1;
            }
            let rel = trim_trailing_path_punct(&input[i..end]);
            let end = i + rel.max(root.len());
            out.push_str(PATH_PLACEHOLDER);
            i = end;
            continue;
        }

        // 3. Windows drive paths (`C:\Users\...`, `C:\\Users\\...`, `D:/work/...`)
        if boundary_before
            && i + 2 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
        {
            let mut end = i + 3;
            while end < bytes.len() && !is_path_delim(bytes[end]) {
                end += 1;
            }
            let rel = trim_trailing_path_punct(&input[i..end]);
            let end = i + rel.max(3);
            out.push_str(PATH_PLACEHOLDER);
            i = end;
            continue;
        }

        // 4. Relative paths containing `/` or `\` ending in a CAD file extension.
        if boundary_before && !is_path_delim(bytes[i]) {
            let mut end = i;
            let mut has_sep = false;
            while end < bytes.len() && !is_path_delim(bytes[end]) {
                if matches!(bytes[end], b'/' | b'\\') {
                    has_sep = true;
                }
                end += 1;
            }
            if has_sep {
                let rel = trim_trailing_path_punct(&input[i..end]);
                let token_lower = &lower[i..i + rel];
                if CAD_FILE_EXTENSIONS
                    .iter()
                    .any(|ext| token_lower.ends_with(ext))
                {
                    out.push_str(PATH_PLACEHOLDER);
                    i += rel;
                    continue;
                }
            }
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Clone, Debug)]
struct DomainRedactionRule {
    needle_lower: String,
    placeholder: String,
    allow_substring: bool,
}

const GENERIC_DIR_NAMES: &[&str] = &[
    "home",
    "users",
    "user",
    "root",
    "tmp",
    "var",
    "opt",
    "mnt",
    "srv",
    "etc",
    "bin",
    "usr",
    "lib",
    "run",
    "dev",
    "work",
    "works",
    "workspace",
    "workspaces",
    "results",
    "result",
    "output",
    "outputs",
    "desktop",
    "documents",
    "downloads",
    "projects",
    "project",
    "boards",
    "board",
    "src",
    "docs",
    "test",
    "tests",
    "data",
    "files",
    "temp",
    "cache",
    "build",
    "target",
    "private",
    "volumes",
];

const GENERIC_DOMAIN_WORDS: &[&str] = &[
    "true",
    "false",
    "null",
    "none",
    "main",
    "default",
    "board",
    "project",
    "untitled",
    "part",
    "parts",
    "component",
    "components",
    "package",
    "footprint",
    "symbol",
    "model",
    "resistor",
    "capacitor",
    "inductor",
    "diode",
    "connector",
    "header",
    "switch",
    "button",
    "wire",
    "net",
    "nets",
    "pin",
    "pins",
    "pad",
    "pads",
    "via",
    "vias",
    "track",
    "tracks",
    "top",
    "bottom",
    "layer",
    "layers",
    "sheet",
    "sheets",
    "text",
    "name",
    "value",
    "kind",
    "type",
    "line",
    "state",
    "input",
    "reply",
    "items",
    "error",
    "errors",
    "warning",
    "warnings",
    "done",
    "call",
    "calls",
    "summary",
    "status",
    "generic",
    "standard",
    "custom",
];

fn is_generic_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    GENERIC_DIR_NAMES.contains(&lower.as_str())
}

fn is_generic_domain_word(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    GENERIC_DOMAIN_WORDS.contains(&lower.as_str())
}

/// Deterministic, project-seeded privacy redactor for Bug Report `chat_log.json`.
///
/// Scrubs:
/// - API keys, bearer tokens, GitHub tokens, URL credentials, and emails.
/// - Filesystem paths (explicit open paths, linked design hints, Unix/Windows
///   rooted paths, `file://` URIs, and relative CAD paths) -> `<PATH>`.
/// - Project titles, board names/slugs, net names, component/part titles,
///   manufacturers, MPNs, file stems, and Hub handles -> deterministic
///   placeholders (`<PROJECT>`, `<BOARD_N>`, `<NET_N>`, `<MFR_N>`, `<MPN_N>`,
///   `<PART_N>`, `<FILE_N>`, `<REDACTED>`).
#[derive(Clone, Debug, Default)]
pub struct ChatLogRedactor {
    path_literals: Vec<String>,
    rules: Vec<DomainRedactionRule>,
    seen: BTreeMap<String, String>,
    board_count: usize,
    net_count: usize,
    mfr_count: usize,
    mpn_count: usize,
    part_count: usize,
    file_count: usize,
}

impl ChatLogRedactor {
    /// Create an empty redactor (still scrubs secrets, credentials, emails,
    /// and generic filesystem paths).
    pub fn new() -> Self {
        Self::default()
    }

    fn register_token(
        &mut self,
        raw: &str,
        min_len: usize,
        allow_generic_word: bool,
        allow_substring: bool,
        make_placeholder: impl FnOnce(&mut Self) -> String,
    ) {
        let trimmed = raw.trim();
        if trimmed.len() < min_len {
            return;
        }
        if !allow_generic_word && is_generic_domain_word(trimmed) {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if self.seen.contains_key(&lower) {
            return;
        }
        let placeholder = make_placeholder(self);
        self.seen.insert(lower.clone(), placeholder.clone());
        self.rules.push(DomainRedactionRule {
            needle_lower: lower,
            placeholder,
            allow_substring,
        });
    }

    /// Register an explicit filesystem path, its parent directories, its file
    /// stem, and its distinctive immediate folder name.
    pub fn add_path(&mut self, path: &Path) {
        let raw = path.to_string_lossy();
        self.add_path_str(&raw);
    }

    /// Register a filesystem path string (Unix or Windows separators).
    pub fn add_path_str(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = trimmed.replace('\\', "/");
        if normalized.contains('/') {
            self.push_path_literal(trimmed);
            if normalized != trimmed {
                self.push_path_literal(&normalized);
            }
            // Add parent directories with at least 2 path segments (e.g. `/home/tester/work/SparkBench`).
            let mut cur = normalized.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                let seg_count = parent.split('/').filter(|s| !s.is_empty()).count();
                if seg_count < 2 {
                    break;
                }
                self.push_path_literal(parent);
                cur = parent;
            }
        }
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(&file_name) = segments.last() {
            let stem = file_name.split_once('.').map_or(file_name, |(s, _)| s);
            if file_name.contains('.') && file_name.len() >= 4 {
                self.add_file_stem(file_name);
            }
            if stem.len() >= 3 {
                self.add_file_stem(stem);
            }
        }
        if segments.len() >= 2 {
            let parent_name = segments[segments.len() - 2];
            if parent_name.len() >= 4 && !is_generic_dir_name(parent_name) {
                self.add_file_stem(parent_name);
            }
        }
    }

    fn push_path_literal(&mut self, literal: &str) {
        let lower = literal.to_ascii_lowercase();
        if lower.len() < 4 {
            return;
        }
        if !self.path_literals.contains(&lower) {
            self.path_literals.push(lower);
        }
    }

    /// Register the active project title or name (`<PROJECT>`).
    pub fn add_project_name(&mut self, name: &str) {
        let trimmed = name.trim();
        let allow_sub = trimmed.len() >= 6 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |_| {
            PROJECT_PLACEHOLDER.to_owned()
        });
    }

    /// Register a board display name or slug (`<BOARD_N>`).
    pub fn add_board_name(&mut self, name: &str) {
        let trimmed = name.trim();
        let allow_sub = trimmed.len() >= 6 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |s| {
            s.board_count += 1;
            format!("<BOARD_{}>", s.board_count)
        });
    }

    /// Register a net, label, bus, or harness name (`<NET_N>`).
    pub fn add_net_name(&mut self, name: &str) {
        let trimmed = name.trim();
        let has_signal_punct = trimmed
            .bytes()
            .any(|b| matches!(b, b'_' | b'+' | b'-' | b'/') || b.is_ascii_digit());
        let min_len = if has_signal_punct { 2 } else { 3 };
        let allow_sub = trimmed.len() >= 6 && has_signal_punct;
        self.register_token(trimmed, min_len, true, allow_sub, |s| {
            s.net_count += 1;
            format!("<NET_{}>", s.net_count)
        });
    }

    /// Register a component manufacturer name (`<MFR_N>`).
    pub fn add_manufacturer(&mut self, mfr: &str) {
        let trimmed = mfr.trim();
        let allow_sub = trimmed.len() >= 6 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |s| {
            s.mfr_count += 1;
            format!("<MFR_{}>", s.mfr_count)
        });
    }

    /// Register a manufacturer part number or distributor SKU (`<MPN_N>`).
    pub fn add_mpn(&mut self, mpn: &str) {
        let trimmed = mpn.trim();
        let allow_sub = trimmed.len() >= 6;
        self.register_token(trimmed, 3, false, allow_sub, |s| {
            s.mpn_count += 1;
            format!("<MPN_{}>", s.mpn_count)
        });
    }

    /// Register a component, part, package, or footprint title (`<PART_N>`).
    pub fn add_part_name(&mut self, name: &str) {
        let trimmed = name.trim();
        let allow_sub = trimmed.len() >= 8 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |s| {
            s.part_count += 1;
            format!("<PART_{}>", s.part_count)
        });
    }

    /// Register a file stem or filename (`<FILE_N>`).
    pub fn add_file_stem(&mut self, stem: &str) {
        let trimmed = stem.trim();
        let allow_sub = trimmed.len() >= 6 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |s| {
            s.file_count += 1;
            format!("<FILE_{}>", s.file_count)
        });
    }

    /// Register an arbitrary sensitive token (author, company, Hub handle) -> `<REDACTED>`.
    pub fn add_redacted(&mut self, token: &str) {
        let trimmed = token.trim();
        let allow_sub = trimmed.len() >= 6 && !is_generic_domain_word(trimmed);
        self.register_token(trimmed, 3, false, allow_sub, |_| {
            REDACTED_PLACEHOLDER.to_owned()
        });
    }

    /// Harvest all sensitive domain identifiers from a [`Project`]: project
    /// title/metadata, every net/label/bus/harness name, every component & part
    /// name, every manufacturer & MPN/SKU, text field overrides, and linked
    /// mechanical design paths/labels.
    pub fn add_project(&mut self, project: &Project) {
        self.add_project_name(&project.name);
        self.add_project_name(&project.properties.title);
        self.add_redacted(&project.properties.author);
        self.add_redacted(&project.properties.company);
        for val in project.properties.custom.values() {
            if val.trim().len() >= 4 {
                self.add_redacted(val);
            }
        }
        for net in project.nets.iter() {
            self.add_net_name(&net.name);
        }
        for label in project.labels.iter() {
            self.add_net_name(&label.name);
        }
        for bus in project.buses.iter() {
            if let Some(label) = bus.label.as_deref() {
                self.add_net_name(label);
            }
        }
        for harness in project.harnesses.iter() {
            self.add_net_name(&harness.name);
        }
        for part in project.library.parts.iter() {
            self.add_manufacturer(&part.definition.manufacturer);
            self.add_mpn(&part.definition.mpn);
            self.add_part_name(&part.meta.name);
            for offer in &part.definition.offers {
                self.add_mpn(&offer.sku);
            }
        }
        for comp in project.library.components.iter() {
            self.add_part_name(&comp.meta.name);
        }
        for pkg in project.library.packages.iter() {
            if pkg.meta.name.trim().len() >= 4 {
                self.add_part_name(&pkg.meta.name);
            }
        }
        for fp in project.library.footprints.iter() {
            if fp.meta.name.trim().len() >= 4 {
                self.add_part_name(&fp.meta.name);
            }
        }
        for inst in project.instances.iter() {
            for ov in inst.properties.values() {
                if let FieldOverride::Assigned(FieldValue::Text(text)) = ov {
                    let t = text.trim();
                    if t.contains('/') || t.contains('\\') {
                        self.add_path_str(t);
                    } else if t.len() >= 4 {
                        self.add_part_name(t);
                    }
                }
            }
        }
        for link in project.assembly_links.iter() {
            self.add_path_str(&link.assembly_hint);
            self.add_path_str(&link.design_hint);
            self.add_part_name(&link.label);
            self.add_part_name(&link.component);
        }
    }

    /// Scrub a free-form string with secret, path, and deterministic project
    /// domain-token redaction.
    pub fn scrub_text(&self, input: &str) -> String {
        let mut text = scrub_secrets(input);
        text = self.scrub_path_literals(&text);
        text = scrub_generic_paths(&text);
        text = self.scrub_domain_rules(&text);
        text
    }

    fn scrub_path_literals(&self, input: &str) -> String {
        if self.path_literals.is_empty() {
            return input.to_owned();
        }
        let mut sorted: Vec<&str> = self.path_literals.iter().map(String::as_str).collect();
        sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        let mut text = input.to_owned();
        for lit in sorted {
            text = replace_case_insensitive_skip_placeholders(&text, lit, PATH_PLACEHOLDER, true);
            // Also match Windows backslash variant of a Unix path literal if present.
            if lit.contains('/') {
                let win = lit.replace('/', "\\");
                text =
                    replace_case_insensitive_skip_placeholders(&text, &win, PATH_PLACEHOLDER, true);
            }
        }
        text
    }

    fn scrub_domain_rules(&self, input: &str) -> String {
        if self.rules.is_empty() {
            return input.to_owned();
        }
        let mut sorted: Vec<&DomainRedactionRule> = self.rules.iter().collect();
        sorted.sort_by(|a, b| {
            b.needle_lower
                .len()
                .cmp(&a.needle_lower.len())
                .then_with(|| a.needle_lower.cmp(&b.needle_lower))
        });

        let mut text = input.to_owned();
        for rule in sorted {
            text = replace_case_insensitive_skip_placeholders(
                &text,
                &rule.needle_lower,
                &rule.placeholder,
                rule.allow_substring,
            );
        }
        text
    }

    /// Scrub every string and non-structural key in `log`, and bound the
    /// serialized JSON to `<= MAX_FEEDBACK_CHAT_LOG_BYTES`.
    pub fn redact_json(&self, log: &Value) -> String {
        self.redact_json_with_limit(log, MAX_FEEDBACK_CHAT_LOG_BYTES)
    }

    /// Scrub `log` and bound serialized JSON to `<= max_bytes`.
    pub fn redact_json_with_limit(&self, log: &Value, max_bytes: usize) -> String {
        let mut scrubbed = scrub_json_value_with(log, self);
        bound_scrubbed_json(&mut scrubbed, max_bytes)
    }
}

/// Find the end byte index if `bytes[i..]` starts an already-emitted
/// placeholder (`<PATH>`, `<NET_1>`, `[REDACTED]`, `[REDACTED_API_KEY]`,
/// `[truncated]`) so later rules never corrupt earlier placeholders.
fn placeholder_span_end(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] == b'<' {
        let mut j = i + 1;
        if j < bytes.len() && bytes[j].is_ascii_uppercase() {
            while j < bytes.len()
                && (bytes[j].is_ascii_uppercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_')
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'>' {
                return Some(j + 1);
            }
        }
    } else if bytes[i] == b'[' {
        for marker in [REDACTED_KEY_MARKER, REDACTED_MARKER, TRUNCATED_MARKER] {
            if bytes[i..].starts_with(marker.as_bytes()) {
                return Some(i + marker.len());
            }
        }
    }
    None
}

fn replace_case_insensitive_skip_placeholders(
    input: &str,
    needle_lower: &str,
    replacement: &str,
    allow_substring: bool,
) -> String {
    if needle_lower.is_empty() || input.len() < needle_lower.len() {
        return input.to_owned();
    }
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let lbytes = lower.as_bytes();
    let nbytes = needle_lower.as_bytes();
    let nlen = nbytes.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some(end) = placeholder_span_end(bytes, i) {
            out.push_str(&input[i..end]);
            i = end;
            continue;
        }
        if i + nlen <= bytes.len() && &lbytes[i..i + nlen] == nbytes {
            let left_ok = allow_substring || i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let right_ok = allow_substring
                || i + nlen == bytes.len()
                || !bytes[i + nlen].is_ascii_alphanumeric();
            if left_ok && right_ok {
                out.push_str(replacement);
                i += nlen;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn scrub_prefixed_tokens(input: &str, prefix: &str, min_tail: usize, replacement: &str) -> String {
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_token_char(bytes[i - 1]);
        if boundary_ok && bytes[i..].starts_with(pbytes) {
            let mut end = i + pbytes.len();
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            if end - (i + pbytes.len()) >= min_tail {
                out.push_str(replacement);
                i = end;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let needle = b"bearer ";
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_ok && lbytes[i..].starts_with(needle) {
            let mut val_start = i + needle.len();
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            let mut end = val_start;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'"' | b'\'' | b',' | b'}' | b']' | b')' | b';')
            {
                end += 1;
            }
            if end > val_start {
                out.push_str(&input[i..val_start]);
                out.push_str(REDACTED_MARKER);
                i = end;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_named_secret(input: &str, key_lower: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let kbytes = key_lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_token_char(bytes[i - 1]);
        if boundary_ok && lbytes[i..].starts_with(kbytes) {
            let after_key = i + kbytes.len();
            let mut p = after_key;
            // Allow closing quote for JSON keys like `"x-api-key": "..."`.
            if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
                p += 1;
            }
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < bytes.len() && matches!(bytes[p], b':' | b'=') {
                p += 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                let quote = if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
                    let q = bytes[p];
                    p += 1;
                    Some(q)
                } else {
                    None
                };
                let val_start = p;
                let mut end = val_start;
                if let Some(q) = quote {
                    while end < bytes.len() && bytes[end] != q && bytes[end] != b'\n' {
                        end += 1;
                    }
                } else {
                    while end < bytes.len()
                        && !matches!(
                            bytes[end],
                            b'\r' | b'\n' | b',' | b'}' | b']' | b';' | b'"' | b'\''
                        )
                    {
                        end += 1;
                    }
                }
                if end > val_start {
                    out.push_str(&input[i..val_start]);
                    out.push_str(REDACTED_MARKER);
                    i = end;
                    continue;
                }
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "x-api-key"
            | "x_api_key"
            | "api_key"
            | "apikey"
            | "sparksmith_token"
            | "access_token"
            | "refresh_token"
            | "bearer_token"
    )
}

fn is_structural_chat_log_key(key: &str) -> bool {
    matches!(
        key,
        "turn_id"
            | "ai_run_id"
            | "items"
            | "turns"
            | "messages"
            | "events"
            | "kind"
            | "text"
            | "context"
            | "attachments"
            | "snapshots"
            | "line"
            | "state"
            | "input"
            | "reply"
            | "id"
            | "label"
            | "changes"
            | "issues_new"
            | "issues_resolved"
            | "new_issues"
            | "end"
            | "title"
            | "summary"
            | "options"
            | "open_nets"
            | "drc_errors"
            | "erc_errors"
            | "portal_overflows"
            | "return_path_breaks"
            | "blocking_count"
            | "fab_summary"
            | "command"
            | "why"
            | "truncated"
            | "note"
            | "reasoning"
            | "error"
            | "name"
            | "arguments"
            | "output"
            | "result"
            | "headers"
            | "role"
            | "content"
            | "tool_calls"
            | "tool_name"
    )
}

fn scrub_json_value_with(value: &Value, redactor: &ChatLogRedactor) -> Value {
    match value {
        Value::String(s) => Value::String(redactor.scrub_text(s)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_json_value_with(item, redactor))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_json_key(k) {
                    out.insert(k.clone(), Value::String(REDACTED_MARKER.to_owned()));
                } else {
                    let clean_key = if is_structural_chat_log_key(k) {
                        k.clone()
                    } else {
                        redactor.scrub_text(k)
                    };
                    out.insert(clean_key, scrub_json_value_with(v, redactor));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn truncate_str_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let keep = max_bytes.saturating_sub(TRUNCATED_MARKER.len() + 1);
    let mut end = keep.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        TRUNCATED_MARKER.to_owned()
    } else {
        format!("{} {TRUNCATED_MARKER}", &s[..end])
    }
}

fn truncate_json_strings(value: &mut Value, max_str_bytes: usize) {
    match value {
        Value::String(s) => {
            if s.len() > max_str_bytes {
                *s = truncate_str_bytes(s, max_str_bytes);
            }
        }
        Value::Array(items) => {
            for item in items {
                truncate_json_strings(item, max_str_bytes);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                truncate_json_strings(v, max_str_bytes);
            }
        }
        _ => {}
    }
}

fn drop_oldest_entries(value: &mut Value) -> bool {
    let marker = json!({ "kind": "truncated", "note": TRUNCATED_MARKER });
    if let Value::Array(arr) = value {
        if arr.len() <= 1 {
            return false;
        }
        let drop_n = (arr.len() / 2).max(1);
        let mut tail = arr.split_off(drop_n);
        let mut next = Vec::with_capacity(tail.len() + 1);
        next.push(marker);
        next.append(&mut tail);
        *arr = next;
        return true;
    }
    if let Value::Object(map) = value {
        for key in ["items", "turns", "messages", "events"] {
            if let Some(Value::Array(arr)) = map.get_mut(key)
                && arr.len() > 2
            {
                let start = usize::from(
                    arr.first()
                        .and_then(|v| v.get("kind"))
                        .and_then(Value::as_str)
                        == Some("truncated"),
                );
                let removable = arr.len().saturating_sub(start);
                if removable <= 1 {
                    continue;
                }
                let drop_n = (removable / 2).max(1);
                let mut kept = arr.split_off(start + drop_n);
                let mut next = Vec::with_capacity(kept.len() + 1);
                next.push(marker);
                next.append(&mut kept);
                *arr = next;
                return true;
            }
        }
    }
    false
}

fn bound_scrubbed_json(scrubbed: &mut Value, max_bytes: usize) -> String {
    if let Ok(encoded) = serde_json::to_string(scrubbed)
        && encoded.len() <= max_bytes
    {
        return encoded;
    }

    // Pass 1: progressively bound oversized tool outputs & text blobs.
    for cap in [8_192usize, 2_048, 512, 160] {
        truncate_json_strings(scrubbed, cap);
        if let Ok(encoded) = serde_json::to_string(scrubbed)
            && encoded.len() <= max_bytes
        {
            return encoded;
        }
    }

    // Pass 2: drop oldest entries from top-level or known log arrays.
    for _ in 0..32 {
        if !drop_oldest_entries(scrubbed) {
            break;
        }
        if let Ok(encoded) = serde_json::to_string(scrubbed)
            && encoded.len() <= max_bytes
        {
            return encoded;
        }
    }

    // Guaranteed bounded valid JSON fallback.
    let fallback = json!({
        "truncated": true,
        "note": TRUNCATED_MARKER,
    });
    let s = serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_owned());
    if s.len() <= max_bytes {
        s
    } else {
        "{}".to_owned()
    }
}

/// Scrub secrets, credentials, emails, and filesystem paths and bound a
/// serialized AI chat / tool log JSON value to `<= MAX_FEEDBACK_CHAT_LOG_BYTES`
/// (512 KiB), cleanly truncating oversized tool outputs with `"[truncated]"`
/// before falling back to dropping the oldest log items.
pub fn redact_chat_log_json(log: &Value) -> String {
    ChatLogRedactor::new().redact_json(log)
}

/// Internal testable entry point allowing a custom byte budget.
pub fn redact_chat_log_json_with_limit(log: &Value, max_bytes: usize) -> String {
    ChatLogRedactor::new().redact_json_with_limit(log, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_secrets_removes_api_keys_bearer_github_and_env_tokens() {
        let raw = concat!(
            "Anthropic key sk-ant-api03-ABCDEF1234567890_secret\n",
            "OpenAI key sk-proj-9876543210abcdefghij\n",
            "Header Authorization: Bearer tok_live_supersecret_999\n",
            "x-api-key: my-secret-header-value\n",
            "SPARKSMITH_TOKEN=ss_tok_secret_value\n",
            "GitHub ghp_0123456789abcdefABCDEF and gho_abcdef0123456789\n",
        );
        let clean = scrub_secrets(raw);
        assert!(!clean.contains("ABCDEF1234567890"), "{clean}");
        assert!(!clean.contains("9876543210abcdefghij"), "{clean}");
        assert!(!clean.contains("tok_live_supersecret_999"), "{clean}");
        assert!(!clean.contains("my-secret-header-value"), "{clean}");
        assert!(!clean.contains("ss_tok_secret_value"), "{clean}");
        assert!(!clean.contains("ghp_0123456789"), "{clean}");
        assert!(!clean.contains("gho_abcdef0123456789"), "{clean}");
        assert!(clean.contains(REDACTED_KEY_MARKER), "{clean}");
        assert!(clean.contains(REDACTED_MARKER), "{clean}");
    }

    #[test]
    fn redact_chat_log_json_scrubs_sensitive_keys_and_truncates_within_limit() {
        let huge = "A".repeat(12_000);
        let payload = json!({
            "turn_id": 7,
            "headers": {
                "Authorization": "Bearer secret-jwt-token",
                "x-api-key": "sk-ant-1234567890abcdef"
            },
            "items": [
                { "kind": "you", "text": "Route the board with token SPARKSMITH_TOKEN=topsecret" },
                { "kind": "call", "name": "layout.autoroute", "reply": huge },
                { "kind": "reply", "text": "Done with sk-proj-abcdefghijklmnop" }
            ]
        });
        let out = redact_chat_log_json_with_limit(&payload, 2_048);
        assert!(out.len() <= 2_048, "len={} exceeded 2048", out.len());
        assert!(!out.contains("secret-jwt-token"));
        assert!(!out.contains("sk-ant-1234567890"));
        assert!(!out.contains("topsecret"));
        assert!(!out.contains("sk-proj-abcdefghijklmnop"));
        assert!(out.contains(TRUNCATED_MARKER), "{out}");
        let parsed: Value = serde_json::from_str(&out).unwrap_or_default();
        assert_eq!(parsed["headers"]["Authorization"], REDACTED_MARKER);
        assert_eq!(parsed["headers"]["x-api-key"], REDACTED_MARKER);
    }

    #[test]
    fn recommend_attachments_matrix_respects_entry_points_signals_and_nda_lock() {
        // 1. HelpMenu auto-checks screenshot when unlocked.
        let help = recommend_attachments(
            FeedbackEntryPoint::HelpMenu,
            None,
            "Button clipped",
            "Close button overlaps title",
            false,
            AiPrivacyMode::EuHybrid,
            false,
        );
        assert!(help.auto_check_screenshot);
        assert!(!help.nda_locked);

        // 2. Shortcut and StatusBar also auto-check screenshot.
        assert!(
            recommend_attachments(
                FeedbackEntryPoint::Shortcut,
                None,
                "",
                "",
                false,
                AiPrivacyMode::Frontier,
                false,
            )
            .auto_check_screenshot
        );
        assert!(
            recommend_attachments(
                FeedbackEntryPoint::StatusBar,
                None,
                "",
                "",
                false,
                AiPrivacyMode::EuSovereign,
                false,
            )
            .auto_check_screenshot
        );

        // 3. NDA lock (locked_sovereign) disables ALL recommendations and auto-check.
        let nda_signals = ChatTurnSignals {
            tool_names: vec!["pcb.autoroute".into(), "render_pcb".into()],
            tool_error_count: 2,
            has_visual_card: true,
            has_placement_card: true,
            has_repair_card: true,
            open_nets: 4,
            drc_errors: 3,
            erc_errors: 1,
        };
        let locked = recommend_attachments(
            FeedbackEntryPoint::HelpMenu,
            Some(&nda_signals),
            "overlap trace autoroute",
            "drc error",
            true,
            AiPrivacyMode::EuHybrid,
            true,
        );
        assert!(locked.nda_locked);
        assert!(!locked.auto_check_screenshot);
        assert!(locked.recommend_screenshot.is_none());
        assert!(locked.recommend_chat_log.is_none());
        assert!(locked.recommend_repro.is_none());

        // 4. AI Chat turn with autoroute + errors: no auto-check screenshot, recommends chat + screenshot + repro.
        let chat_route = recommend_attachments(
            FeedbackEntryPoint::AiChatTurn,
            Some(&ChatTurnSignals {
                tool_names: vec!["pcb.autoroute".into()],
                tool_error_count: 2,
                has_repair_card: true,
                open_nets: 3,
                ..Default::default()
            }),
            "Failed to route SPI",
            "Left open nets",
            true,
            AiPrivacyMode::EuHybrid,
            false,
        );
        assert!(!chat_route.auto_check_screenshot);
        assert!(
            chat_route
                .recommend_chat_log
                .as_deref()
                .is_some_and(|r| r.contains("2 error"))
        );
        assert!(chat_route.recommend_screenshot.is_some());
        assert!(chat_route.recommend_repro.is_some());

        // 5. Same AI Chat turn under EuSovereign privacy mode: repro is NOT recommended!
        let chat_sovereign = recommend_attachments(
            FeedbackEntryPoint::AiChatTurn,
            Some(&ChatTurnSignals {
                tool_names: vec!["pcb.autoroute".into()],
                tool_error_count: 1,
                open_nets: 2,
                ..Default::default()
            }),
            "",
            "",
            true,
            AiPrivacyMode::EuSovereign,
            false,
        );
        assert!(!chat_sovereign.auto_check_screenshot);
        assert!(chat_sovereign.recommend_chat_log.is_some());
        assert!(chat_sovereign.recommend_repro.is_none());

        // 6. Plain text AI chat turn (no visual/routing tools, no visual/routing keywords):
        // recommends chat log ONLY, NOT screenshot or repro.
        let chat_text_only = recommend_attachments(
            FeedbackEntryPoint::AiChatHeader,
            Some(&ChatTurnSignals {
                tool_names: vec!["find".into(), "describe".into()],
                ..Default::default()
            }),
            "Wrong resistor calculation",
            "The explanation used 1k instead of 10k.",
            true,
            AiPrivacyMode::Frontier,
            false,
        );
        assert!(!chat_text_only.auto_check_screenshot);
        assert!(chat_text_only.recommend_chat_log.is_some());
        assert!(chat_text_only.recommend_screenshot.is_none());
        assert!(chat_text_only.recommend_repro.is_none());
    }

    #[test]
    fn chat_log_redactor_scrubs_paths_credentials_emails_and_project_tokens() {
        use sparksmith_core::ContentHash;
        use sparksmith_core::ids::{DefinitionId, Revision};
        use sparksmith_core::library::{DefinitionMeta, PartDefinition, Published};
        use sparksmith_core::model::assembly_link::{AssemblyLink, AssemblyLinkId};
        use sparksmith_core::model::{Net, Project};

        let mut project = Project {
            name: "SparkBench".into(),
            ..Default::default()
        };
        project.properties.title = "SparkBench 100W".into();
        project.properties.author = "Alice Engineer".into();
        project.properties.company = "Acme Hardware Labs".into();
        project.nets.extend([
            Net {
                id: 1,
                name: "VBUS_PD".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 2,
                name: "USB_DM".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 3,
                name: "QSPI".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 4,
                name: "OUT_LED_DRV".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 5,
                name: "CAN_BUS".into(),
                terminals: Vec::new(),
            },
        ]);
        project.library.parts.push(Published {
            id: DefinitionId(10),
            revision: Revision(1),
            meta: DefinitionMeta {
                name: "Yageo 10k 0603".into(),
                ..Default::default()
            },
            definition: PartDefinition {
                manufacturer: "Yageo".into(),
                mpn: "RC0603FR-0710KL".into(),
                ..Default::default()
            },
        });
        project.assembly_links.push(AssemblyLink {
            id: AssemblyLinkId(1),
            label: "CNC Enclosure".into(),
            assembly_hint: "/results/beta3/work/sparkbench-100w-enclosure-board-a.sc".into(),
            design_hint: "/home/tester/work/SparkBench/board-a.sc".into(),
            component: "BoardA_Chassis".into(),
            file_sha256: ContentHash::default(),
            board_revision: None,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            board_sha256: None,
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: None,
            next_ref: 1,
        });

        let mut redactor = ChatLogRedactor::new();
        redactor.add_project(&project);
        redactor.add_path(Path::new(
            "/home/tester/work/SparkBench/sparkbench-main.sparksmith",
        ));
        redactor.add_board_name("mainboard");

        let raw = json!({
            "turn_id": 42,
            "items": [
                {
                    "kind": "you",
                    "text": "Route VBUS_PD, USB_DM, QSPI, OUT_LED_DRV and CAN_BUS on SparkBench (/home/tester/work/SparkBench/sparkbench-main.sparksmith) or C:\\Users\\alice\\SparkBench\\main.sparksmith",
                    "context": "file=/results/beta3/work/sparkbench-100w-enclosure-board-a.sc contact=alice@acme-corp.io",
                    "attachments": ["/home/tester/work/SparkBench/notes.pdf"]
                },
                {
                    "kind": "reasoning",
                    "text": "Checking Yageo RC0603FR-0710KL on VBUS_PD and QSPI in /results/beta3/work with https://alice:topsecret@hub.example.com/api"
                },
                {
                    "kind": "call",
                    "line": "query project.bom",
                    "state": "done",
                    "input": "{\"board\":\"mainboard\",\"net\":\"OUT_LED_DRV\"}",
                    "reply": "{\"project\":\"SparkBench\",\"path\":\"/home/tester/work/SparkBench/sparkbench-main.sparksmith\",\"nets\":[\"VBUS_PD\",\"USB_DM\",\"QSPI\",\"OUT_LED_DRV\",\"CAN_BUS\"],\"bom\":[{\"manufacturer\":\"Yageo\",\"mpn\":\"RC0603FR-0710KL\"}]}"
                },
                {
                    "kind": "reply",
                    "text": "Updated SparkBench (sparkbench-main) for Alice Engineer at Acme Hardware Labs using Bearer secret_tok_999 and sk-ant-api03-ABCDEF1234567890."
                }
            ]
        });

        let redacted = redactor.redact_json(&raw);
        let lower = redacted.to_ascii_lowercase();
        for forbidden in [
            "/home/",
            "/results/",
            "c:\\users\\",
            "tester",
            "sparkbench",
            "vbus_pd",
            "usb_dm",
            "qspi",
            "out_led_drv",
            "can_bus",
            "yageo",
            "rc0603fr-0710kl",
            "alice@acme-corp.io",
            "topsecret",
            "secret_tok_999",
            "abcdef1234567890",
            "alice engineer",
            "acme hardware labs",
            "mainboard",
            "enclosure-board-a.sc",
        ] {
            assert!(
                !lower.contains(forbidden),
                "leaked forbidden token '{forbidden}' in redacted chat_log.json:\n{redacted}"
            );
        }
        // Valid JSON with deterministic placeholders preserved.
        let parsed: Value = serde_json::from_str(&redacted).unwrap_or_default();
        assert_eq!(parsed["turn_id"], 42);
        assert!(redacted.contains("<PATH>"), "{redacted}");
        assert!(redacted.contains("<PROJECT>"), "{redacted}");
        assert!(redacted.contains("<NET_1>"), "{redacted}");
        assert!(redacted.contains("<MFR_1>"), "{redacted}");
        assert!(redacted.contains("<MPN_1>"), "{redacted}");
    }
}
