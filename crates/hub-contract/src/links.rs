//! Canonical `sparksmith://` project and spatial review-pin deep-link contract.
//!
//! Both Hub web (`sharepaths.ts` / Studio) and Desktop share this wire grammar
//! so links emitted by Hub parse losslessly in Desktop without view-name drift
//! or dropped board/note/3D target metadata.
use crate::ids::{BoardSlug, ContentHash};
use crate::project::ProjectRef;
use crate::publish::{EntryName, PublisherSlug};
use crate::review::{NoteView, ProjectNote};
use crate::route::{percent_decode, percent_encode};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// URI scheme prefix for all Sparksmith Desktop deep links.
pub const DEEP_LINK_SCHEME: &str = "sparksmith://";
/// Maximum total UTF-8 length of a deep-link URI.
pub const MAX_DEEP_LINK_LEN: usize = 2048;
/// Maximum length of a `refdes` query parameter.
pub const MAX_REFDES_LEN: usize = 64;
/// Maximum length of a 3D `node` (`node_key`) query parameter.
pub const MAX_NODE_KEY_LEN: usize = 64;
/// Maximum length of a co-op `room` query parameter.
pub const MAX_ROOM_ID_LEN: usize = 128;

/// Canonical workspace view targeted by a `sparksmith://open/project/...` link.
///
/// Wire semantics:
/// - Canonical emitted values match [`NoteView`]: `"general"`, `"schematic"`,
///   `"layout"`, `"3d"`, `"assembly"`, and `"bom"`.
/// - Parsing also accepts `"pcb"` as a wire alias for [`Self::Layout`] so links
///   emitted by older Hub builds (`?view=pcb`) resolve identically to `?view=layout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeepLinkView {
    #[serde(rename = "general")]
    General,
    #[serde(rename = "schematic")]
    Schematic,
    #[serde(rename = "layout", alias = "pcb")]
    Layout,
    #[serde(rename = "3d")]
    ThreeD,
    #[serde(rename = "assembly")]
    Assembly,
    #[serde(rename = "bom")]
    Bom,
}

impl DeepLinkView {
    /// Canonical wire string emitted when formatting a deep link.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Schematic => "schematic",
            Self::Layout => "layout",
            Self::ThreeD => "3d",
            Self::Assembly => "assembly",
            Self::Bom => "bom",
        }
    }

    /// Parse a wire `view` value, accepting `"pcb"` as an alias for [`Self::Layout`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "general" => Some(Self::General),
            "schematic" => Some(Self::Schematic),
            "layout" | "pcb" => Some(Self::Layout),
            "3d" => Some(Self::ThreeD),
            "assembly" => Some(Self::Assembly),
            "bom" => Some(Self::Bom),
            _ => None,
        }
    }
}

impl fmt::Display for DeepLinkView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<NoteView> for DeepLinkView {
    fn from(view: NoteView) -> Self {
        match view {
            NoteView::General => Self::General,
            NoteView::Schematic => Self::Schematic,
            NoteView::Layout => Self::Layout,
            NoteView::ThreeD => Self::ThreeD,
            NoteView::Assembly => Self::Assembly,
            NoteView::Bom => Self::Bom,
        }
    }
}

impl From<DeepLinkView> for NoteView {
    fn from(view: DeepLinkView) -> Self {
        match view {
            DeepLinkView::General => Self::General,
            DeepLinkView::Schematic => Self::Schematic,
            DeepLinkView::Layout => Self::Layout,
            DeepLinkView::ThreeD => Self::ThreeD,
            DeepLinkView::Assembly => Self::Assembly,
            DeepLinkView::Bom => Self::Bom,
        }
    }
}

/// Canonical `sparksmith://open/project/{publisher}/{project}[?...]` deep link
/// covering project opens, historic multi-board revisions, co-op rooms, and
/// 2D/3D spatial review pins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDeepLink {
    pub project: ProjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<DeepLinkView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
}

impl ProjectDeepLink {
    /// Construct a minimal project deep link with no optional query parameters.
    pub fn new(project: ProjectRef) -> Self {
        Self {
            project,
            board: None,
            rev: None,
            room: None,
            note: None,
            view: None,
            x_nm: None,
            y_nm: None,
            z_nm: None,
            node: None,
            refdes: None,
        }
    }

    /// Build a canonical review-pin deep link from a [`ProjectNote`].
    pub fn from_note(project: ProjectRef, note: &ProjectNote) -> Self {
        let mut link = Self::new(project);
        link.board = note.board.clone();
        link.rev = note.revision_sha;
        link.note = (note.id > 0).then_some(note.id);
        link.view = Some(DeepLinkView::from(note.view));
        if let (Some(x), Some(y)) = (note.x_nm, note.y_nm) {
            link.x_nm = Some(x);
            link.y_nm = Some(y);
        } else if let Some(pos) = note.local_pos_mm
            && pos.iter().all(|v| v.is_finite())
        {
            link.x_nm = Some((pos[0] * 1_000_000.0).round() as i64);
            link.y_nm = Some((pos[1] * 1_000_000.0).round() as i64);
            link.z_nm = Some((pos[2] * 1_000_000.0).round() as i64);
        }
        if let Some(node_key) = note.node_key.as_deref()
            && validate_node_key(node_key).is_ok()
        {
            link.node = Some(node_key.trim().to_owned());
        }
        if let Some(refdes) = note.refdes.as_deref()
            && validate_refdes(refdes).is_ok()
        {
            link.refdes = Some(refdes.trim().to_owned());
        }
        link
    }

    /// Publisher slug of the target project.
    pub fn publisher(&self) -> &PublisherSlug {
        &self.project.publisher
    }

    /// Project slug of the target project.
    pub fn project_name(&self) -> &EntryName {
        &self.project.project
    }

    /// Whether this link carries any review-pin / spatial jump target metadata.
    pub fn has_spatial_target(&self) -> bool {
        self.note.is_some()
            || self.view.is_some()
            || self.x_nm.is_some()
            || self.y_nm.is_some()
            || self.z_nm.is_some()
            || self.node.is_some()
            || self.refdes.is_some()
    }

    /// Validate all optional string/numeric fields before formatting.
    pub fn check(&self) -> Result<()> {
        if let Some(room) = self.room.as_deref() {
            validate_room_id(room)?;
        }
        if self.note == Some(0) {
            return Err(Error::Invalid(
                "note parameter must be a positive integer".into(),
            ));
        }
        if let Some(node) = self.node.as_deref() {
            validate_node_key(node)?;
        }
        if let Some(refdes) = self.refdes.as_deref() {
            validate_refdes(refdes)?;
        }
        Ok(())
    }

    /// Parse a `sparksmith://open/project/{publisher}/{project}[?...]` URI.
    ///
    /// Accepts both canonical `view=layout` and legacy Hub `view=pcb` (normalized
    /// to [`DeepLinkView::Layout`]). Unknown query parameters are ignored; for
    /// repeated query keys the last value wins.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(Error::Invalid("link contains control characters".into()));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Invalid("empty link".into()));
        }
        if trimmed.len() > MAX_DEEP_LINK_LEN {
            return Err(Error::TooLarge(format!(
                "link exceeds maximum length of {MAX_DEEP_LINK_LEN} bytes"
            )));
        }
        if !has_scheme(trimmed) {
            return Err(Error::Invalid(format!(
                "link must start with {DEEP_LINK_SCHEME}"
            )));
        }
        let after_scheme = trimmed
            .get(DEEP_LINK_SCHEME.len()..)
            .ok_or_else(|| Error::Invalid(format!("link must start with {DEEP_LINK_SCHEME}")))?;
        let without_fragment = after_scheme.split('#').next().unwrap_or(after_scheme);
        let (path_part, query_part) = match without_fragment.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (without_fragment, None),
        };
        let path_part = path_part.trim_end_matches('/');
        if path_part.is_empty() {
            return Err(Error::Invalid("link has no action".into()));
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
            return Err(Error::Invalid("link path contains invalid segments".into()));
        }

        let ["open", "project", publisher, project] = segments.as_slice() else {
            return Err(Error::Invalid(
                "project link path must be open/project/{publisher}/{project}".into(),
            ));
        };
        let publisher = PublisherSlug::parse(publisher)
            .ok_or_else(|| Error::Invalid(format!("invalid publisher '{publisher}'")))?;
        let project = EntryName::parse(project)
            .ok_or_else(|| Error::Invalid(format!("invalid project name '{project}'")))?;

        let query = match query_part {
            Some(q) => parse_query(q)?,
            None => Vec::new(),
        };

        let board = match query_value(&query, "board") {
            Some(raw) => Some(
                BoardSlug::parse(raw)
                    .ok_or_else(|| Error::Invalid(format!("invalid board parameter '{raw}'")))?,
            ),
            None => None,
        };
        let rev = match query_value(&query, "rev") {
            Some(raw) => Some(ContentHash::parse(raw).ok_or_else(|| {
                Error::Invalid(
                    "revision parameter must be a 64-character SHA-256 hex digest".into(),
                )
            })?),
            None => None,
        };
        let room = match query_value(&query, "room") {
            Some(raw) => Some(validate_room_id(raw)?),
            None => None,
        };
        let note = match query_value(&query, "note") {
            Some(raw) => Some(parse_note_id(raw)?),
            None => None,
        };
        let view = match query_value(&query, "view") {
            Some(raw) => Some(DeepLinkView::parse(raw).ok_or_else(|| {
                Error::Invalid(
                    "view parameter must be layout (or pcb), schematic, 3d, assembly, bom, or general"
                        .into(),
                )
            })?),
            None => None,
        };
        let x_nm = match query_value(&query, "x_nm") {
            Some(raw) => Some(parse_coord_nm(raw, "x_nm")?),
            None => None,
        };
        let y_nm = match query_value(&query, "y_nm") {
            Some(raw) => Some(parse_coord_nm(raw, "y_nm")?),
            None => None,
        };
        let z_nm = match query_value(&query, "z_nm") {
            Some(raw) => Some(parse_coord_nm(raw, "z_nm")?),
            None => None,
        };
        let node = match query_value(&query, "node") {
            Some(raw) => Some(validate_node_key(raw)?),
            None => None,
        };
        let refdes = match query_value(&query, "refdes") {
            Some(raw) => Some(validate_refdes(raw)?),
            None => None,
        };

        Ok(Self {
            project: ProjectRef { publisher, project },
            board,
            rev,
            room,
            note,
            view,
            x_nm,
            y_nm,
            z_nm,
            node,
            refdes,
        })
    }

    /// Format this deep link into its canonical `sparksmith://open/project/...` URI.
    ///
    /// Parameters are emitted in deterministic canonical order:
    /// `board`, `rev`, `room`, `note`, `view`, `x_nm`, `y_nm`, `z_nm`, `node`, `refdes`.
    /// [`DeepLinkView::Layout`] always emits canonical `view=layout`.
    pub fn to_uri(&self) -> Result<String> {
        self.check()?;
        let mut params = Vec::new();
        if let Some(board) = &self.board {
            params.push(format!("board={board}"));
        }
        if let Some(rev) = &self.rev {
            params.push(format!("rev={rev}"));
        }
        if let Some(room) = &self.room {
            params.push(format!("room={}", percent_encode(room)));
        }
        if let Some(note) = self.note {
            params.push(format!("note={note}"));
        }
        if let Some(view) = self.view {
            params.push(format!("view={}", view.as_str()));
        }
        if let Some(x) = self.x_nm {
            params.push(format!("x_nm={x}"));
        }
        if let Some(y) = self.y_nm {
            params.push(format!("y_nm={y}"));
        }
        if let Some(z) = self.z_nm {
            params.push(format!("z_nm={z}"));
        }
        if let Some(node) = &self.node {
            params.push(format!("node={}", percent_encode(node)));
        }
        if let Some(refdes) = &self.refdes {
            params.push(format!("refdes={}", percent_encode(refdes)));
        }
        let base = format!(
            "{DEEP_LINK_SCHEME}open/project/{}/{}",
            self.project.publisher, self.project.project
        );
        let uri = if params.is_empty() {
            base
        } else {
            format!("{base}?{}", params.join("&"))
        };
        if uri.len() > MAX_DEEP_LINK_LEN {
            return Err(Error::TooLarge(format!(
                "formatted link exceeds maximum length of {MAX_DEEP_LINK_LEN} bytes"
            )));
        }
        Ok(uri)
    }
}

fn has_scheme(raw: &str) -> bool {
    raw.len() >= DEEP_LINK_SCHEME.len()
        && raw
            .get(..DEEP_LINK_SCHEME.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(DEEP_LINK_SCHEME))
}

fn parse_query(query: &str) -> Result<Vec<(String, String)>> {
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
            .ok_or_else(|| Error::Invalid("malformed query parameter in link".into()))?;
        let key = percent_decode(k)
            .ok_or_else(|| Error::Invalid("invalid percent-encoding in query key".into()))?;
        let val = percent_decode(v)
            .ok_or_else(|| Error::Invalid("invalid percent-encoding in query value".into()))?;
        if key.bytes().any(|b| b < 0x20 || b == 0x7f) || val.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(Error::Invalid(
                "query parameter contains control characters".into(),
            ));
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

fn parse_note_id(raw: &str) -> Result<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Invalid(
            "note parameter must be a positive integer".into(),
        ));
    }
    let id = raw
        .parse::<u64>()
        .map_err(|_| Error::Invalid("note parameter is out of range".into()))?;
    if id == 0 {
        return Err(Error::Invalid(
            "note parameter must be a positive integer".into(),
        ));
    }
    Ok(id)
}

fn parse_coord_nm(raw: &str, label: &str) -> Result<i64> {
    if raw.is_empty() {
        return Err(Error::Invalid(format!(
            "{label} parameter must be an integer in nanometres"
        )));
    }
    raw.parse::<i64>().map_err(|_| {
        Error::Invalid(format!(
            "{label} parameter must be an integer in nanometres"
        ))
    })
}

fn validate_refdes(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_REFDES_LEN
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || !trimmed.chars().all(|c| c.is_ascii_graphic())
    {
        return Err(Error::Invalid(
            "invalid refdes parameter in project link".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_node_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_NODE_KEY_LEN
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
    {
        return Err(Error::Invalid(
            "invalid node parameter in project link".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_room_id(raw: &str) -> Result<String> {
    if raw.is_empty()
        || raw.len() > MAX_ROOM_ID_LEN
        || raw == "."
        || raw == ".."
        || raw.starts_with('.')
        || raw.contains("..")
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(Error::Invalid(
            "invalid room parameter in project link".into(),
        ));
    }
    Ok(raw.to_owned())
}

/// Golden cross-product deep-link URI test vector: `(input_uri, canonical_uri)`.
pub const GOLDEN_PROJECT_DEEP_LINK_VECTORS: &[(&str, &str)] = &[
    // 1. Legacy Hub review pin using `view=pcb` normalizes to canonical `view=layout`.
    (
        "sparksmith://open/project/acme/blinky?rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&view=pcb&x_nm=34500000&y_nm=19250000&refdes=R1",
        "sparksmith://open/project/acme/blinky?rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&view=layout&x_nm=34500000&y_nm=19250000&refdes=R1",
    ),
    // 2. Canonical `view=layout` review pin with board, rev, note, coords, and refdes.
    (
        "sparksmith://open/project/acme/blinky?board=main&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=42&view=layout&x_nm=34500000&y_nm=19250000&refdes=R1",
        "sparksmith://open/project/acme/blinky?board=main&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=42&view=layout&x_nm=34500000&y_nm=19250000&refdes=R1",
    ),
    // 3. Schematic review pin (`view=schematic`).
    (
        "sparksmith://open/project/acme/blinky?board=main&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=7&view=schematic&x_nm=12000000&y_nm=-4500000&refdes=U1",
        "sparksmith://open/project/acme/blinky?board=main&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=7&view=schematic&x_nm=12000000&y_nm=-4500000&refdes=U1",
    ),
    // 4. 3D assembly review pin (`view=3d`) with `z_nm` and `node`.
    (
        "sparksmith://open/project/acme/drone?board=carrier&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier",
        "sparksmith://open/project/acme/drone?board=carrier&rev=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier",
    ),
    // 5. Multi-board historic revision with explicit `board` + `rev` + `note`.
    (
        "sparksmith://open/project/acme/multi-board?board=sensor-pod&rev=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210&note=18&view=layout&x_nm=5000000&y_nm=8000000&refdes=C12",
        "sparksmith://open/project/acme/multi-board?board=sensor-pod&rev=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210&note=18&view=layout&x_nm=5000000&y_nm=8000000&refdes=C12",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::NoteStatus;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn golden_project_deep_link_vectors_parse_and_format_canonically() -> Result<()> {
        for &(input, expected_canonical) in GOLDEN_PROJECT_DEEP_LINK_VECTORS {
            let parsed = ProjectDeepLink::parse(input)?;
            let formatted = parsed.to_uri()?;
            assert_eq!(formatted, expected_canonical, "input={input}");
            let reparsed = ProjectDeepLink::parse(&formatted)?;
            assert_eq!(reparsed, parsed, "canonical={formatted}");
        }
        Ok(())
    }

    #[test]
    fn hub_review_pin_view_pcb_parses_as_layout_and_emits_layout() -> Result<()> {
        let uri = format!(
            "sparksmith://open/project/acme/blinky?rev={SHA}&view=pcb&x_nm=34500000&y_nm=19250000&refdes=R1"
        );
        let parsed = ProjectDeepLink::parse(&uri)?;
        assert_eq!(parsed.publisher().as_str(), "acme");
        assert_eq!(parsed.project_name().as_str(), "blinky");
        assert_eq!(parsed.rev, ContentHash::parse(SHA));
        assert_eq!(parsed.view, Some(DeepLinkView::Layout));
        assert_eq!(parsed.x_nm, Some(34_500_000));
        assert_eq!(parsed.y_nm, Some(19_250_000));
        assert_eq!(parsed.z_nm, None);
        assert_eq!(parsed.refdes.as_deref(), Some("R1"));
        assert!(parsed.has_spatial_target());
        let formatted = parsed.to_uri()?;
        assert!(formatted.contains("view=layout"), "{formatted}");
        assert!(!formatted.contains("view=pcb"), "{formatted}");
        Ok(())
    }

    #[test]
    fn three_d_pin_preserves_z_nm_and_node_key() -> Result<()> {
        let uri = format!(
            "sparksmith://open/project/acme/drone?board=carrier&rev={SHA}&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier"
        );
        let parsed = ProjectDeepLink::parse(&uri)?;
        assert_eq!(
            parsed.board.as_ref().map(BoardSlug::as_str),
            Some("carrier")
        );
        assert_eq!(parsed.note, Some(99));
        assert_eq!(parsed.view, Some(DeepLinkView::ThreeD));
        assert_eq!(parsed.x_nm, Some(10_500_000));
        assert_eq!(parsed.y_nm, Some(-2_250_000));
        assert_eq!(parsed.z_nm, Some(4_800_000));
        assert_eq!(parsed.node.as_deref(), Some("pcb__carrier"));
        assert_eq!(parsed.to_uri()?, uri);
        Ok(())
    }

    #[test]
    fn builds_canonical_deep_link_from_project_note() -> Result<()> {
        let project = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or_else(|| Error::Invalid("pub".into()))?,
            project: EntryName::parse("drone").ok_or_else(|| Error::Invalid("proj".into()))?,
        };
        let note = ProjectNote {
            id: 55,
            board: BoardSlug::parse("sensor-pod"),
            revision_sha: ContentHash::parse(SHA),
            assembly_rev: None,
            view: NoteView::ThreeD,
            x_nm: None,
            y_nm: None,
            layer: None,
            refdes: Some("J2".into()),
            node_key: Some("mech__enclosure".into()),
            local_pos_mm: Some([12.5, -3.25, 7.0]),
            normal_dir: Some([0.0, 0.0, 1.0]),
            discipline: None,
            severity: None,
            status: NoteStatus::Open,
            author_email: "ada@acme.example".into(),
            body: "Check lid clearance.".into(),
            created_at: 100,
            updated_at: 100,
            resolved_at: None,
            replies: Vec::new(),
        };
        let link = ProjectDeepLink::from_note(project, &note);
        let uri = link.to_uri()?;
        assert_eq!(
            uri,
            format!(
                "sparksmith://open/project/acme/drone?board=sensor-pod&rev={SHA}&note=55&view=3d&x_nm=12500000&y_nm=-3250000&z_nm=7000000&node=mech__enclosure&refdes=J2"
            )
        );
        assert_eq!(ProjectDeepLink::parse(&uri)?, link);
        Ok(())
    }

    #[test]
    fn rejects_invalid_deep_links() {
        let bad = [
            "",
            "https://hub.sparksmith.io/b/acme/blinky",
            "sparksmith://open/part/acme/r0603",
            "sparksmith://open/project/acme/blinky?view=gerber",
            "sparksmith://open/project/acme/blinky?rev=not-a-sha",
            "sparksmith://open/project/acme/blinky?board=BAD_BOARD",
            "sparksmith://open/project/acme/blinky?note=0",
            "sparksmith://open/project/acme/blinky?note=-5",
            "sparksmith://open/project/acme/blinky?z_nm=abc",
            "sparksmith://open/project/acme/blinky?node=bad/node",
            "sparksmith://open/project/acme/blinky?refdes=R1/R2",
            "sparksmith://open/project/acme/blinky\n",
        ];
        for uri in bad {
            assert!(
                ProjectDeepLink::parse(uri).is_err(),
                "expected rejection for {uri:?}"
            );
        }
    }
}
