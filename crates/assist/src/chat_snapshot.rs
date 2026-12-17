//! Ephemeral spatial spot snapshots attached to AI chat turns.
//!
//! **Persistence invariant:** [`ChatSnapshotAttachment`] lives strictly in
//! in-memory UI/chat session state for the duration of a conversation. It is
//! NEVER stored in `sparksmith_core::Project` and NEVER serialized into
//! `.sparksmith` files.

use crate::model::{Image, Part};
use base64::Engine as _;
use sparksmith_core::CopperLayer;
use sparksmith_core::ids::SheetId;
use sparksmith_core::spatial::{SpatialHits, SpatialQuery, SpatialView};
use sparksmith_core::units::PointNm;

/// Upper bound on an attached cropped PNG snapshot (4 MiB) so oversized
/// captures never exhaust memory or request budgets.
pub const MAX_SNAPSHOT_PNG_BYTES: usize = 4 * 1024 * 1024;

/// 3D raycast / assembly spatial pick coordinates (aligned with Hub 3D pin
/// vocabulary: `node_key`, `local_pos_mm`, `normal_dir`).
#[derive(Clone, Debug, PartialEq)]
pub struct ThreeDSpatialPick {
    pub node_key: String,
    pub local_pos_mm: [f64; 3],
    pub normal_dir: [f32; 3],
}

/// Camera / viewport pan target stored on a snapshot so clicking a sent
/// thumbnail in the chat transcript jumps back to the captured spot.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapshotTarget {
    Schematic {
        sheet_id: SheetId,
        center_nm: PointNm,
        bounds_nm: Option<(PointNm, PointNm)>,
    },
    Layout {
        center_nm: PointNm,
        bounds_nm: Option<(PointNm, PointNm)>,
        layer: Option<CopperLayer>,
    },
    ThreeD {
        node_key: Option<String>,
        pos_mm: [f64; 3],
        normal_dir: Option<[f32; 3]>,
    },
}

impl SnapshotTarget {
    /// Derive a 2D pan target from [`SpatialHits`].
    pub fn from_hits(hits: &SpatialHits) -> Self {
        let center_nm = hits.query.center_nm();
        let bounds_nm = match hits.query {
            SpatialQuery::Point(_) => None,
            SpatialQuery::Rect { min, max } => Some((min, max)),
        };
        match hits.view {
            SpatialView::Schematic => Self::Schematic {
                sheet_id: hits.sheet_id.unwrap_or(SheetId::FIRST),
                center_nm,
                bounds_nm,
            },
            SpatialView::Layout => Self::Layout {
                center_nm,
                bounds_nm,
                layer: hits.active_layer,
            },
            SpatialView::ThreeD => {
                let [x, y] = center_nm.to_mm_f64();
                Self::ThreeD {
                    node_key: None,
                    pos_mm: [x, y, 0.0],
                    normal_dir: None,
                }
            }
        }
    }
}

/// Placed footprint closest to a captured spatial spot, attached automatically
/// so AI Chat immediately receives exact `refdes`, instance ID, `(x, y)` mm
/// pose, board layer, and distance without extra round-trips.
#[derive(Clone, Debug, PartialEq)]
pub struct NearbyFootprint {
    pub designator: String,
    pub instance_id: u64,
    pub x_mm: f64,
    pub y_mm: f64,
    pub layer: String,
    pub distance_mm: f64,
}

/// One ephemeral spatial snapshot queued into an AI chat turn (`#1`, `#2`, …).
///
/// Intentionally does NOT derive `Serialize` or `Deserialize` into any project
/// document structure; it exists strictly in session memory.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatSnapshotAttachment {
    /// Turn-local / session display index (`1` renders as `#1`).
    pub id: u32,
    pub view: SpatialView,
    pub query_summary: String,
    pub hits: SpatialHits,
    pub three_d_pick: Option<ThreeDSpatialPick>,
    /// Nearest 1–3 placed PCB footprints around this spot for immediate AI context.
    pub nearby_footprints: Vec<NearbyFootprint>,
    pub png_bytes: Option<Vec<u8>>,
    pub target: SnapshotTarget,
}

impl ChatSnapshotAttachment {
    /// Construct a 2D (Schematic or PCB Layout) ephemeral snapshot from core
    /// [`SpatialHits`].
    pub fn from_2d_hits(id: u32, hits: SpatialHits, png_bytes: Option<Vec<u8>>) -> Self {
        let view = hits.view;
        let query_summary = hits.summary_line();
        let target = SnapshotTarget::from_hits(&hits);
        Self {
            id,
            view,
            query_summary,
            hits,
            three_d_pick: None,
            nearby_footprints: Vec::new(),
            png_bytes: clamp_png(png_bytes),
            target,
        }
    }

    /// Construct a 3D / Assembly ephemeral snapshot from a 3D pick and optional
    /// projected hits.
    pub fn from_3d_pick(
        id: u32,
        pick: ThreeDSpatialPick,
        hits: SpatialHits,
        png_bytes: Option<Vec<u8>>,
    ) -> Self {
        let query_summary = if let Some(refdes) = hits.primary_refdes() {
            format!("3D {refdes} ({})", pick.node_key)
        } else {
            format!(
                "3D {} ({:.2}, {:.2}, {:.2}) mm",
                pick.node_key, pick.local_pos_mm[0], pick.local_pos_mm[1], pick.local_pos_mm[2]
            )
        };
        let target = SnapshotTarget::ThreeD {
            node_key: Some(pick.node_key.clone()),
            pos_mm: pick.local_pos_mm,
            normal_dir: Some(pick.normal_dir),
        };
        Self {
            id,
            view: SpatialView::ThreeD,
            query_summary,
            hits,
            three_d_pick: Some(pick),
            nearby_footprints: Vec::new(),
            png_bytes: clamp_png(png_bytes),
            target,
        }
    }

    /// Attach the nearest 1–3 placed PCB footprints to this spatial snapshot.
    pub fn with_nearby_footprints(mut self, footprints: Vec<NearbyFootprint>) -> Self {
        self.nearby_footprints = footprints;
        self
    }

    /// Concise composer / transcript chip title (e.g. `#1 R1 · 2 tracks`).
    pub fn chip_label(&self) -> String {
        format!("#{} {}", self.id, self.query_summary)
    }

    /// Deterministic structured CAD context text sent to the model so tool
    /// calls can target exact object IDs and findings without guessing.
    pub fn structured_context(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "### Spatial Snapshot #{} ({})",
            self.id,
            self.view.label()
        ));
        lines.push(format!(
            "- Region: {} ({})",
            self.hits.query.format_mm(),
            if self.hits.query.is_rect() {
                "rectangle"
            } else {
                "point"
            }
        ));
        if let Some(sheet_id) = self.hits.sheet_id {
            lines.push(format!("- Sheet: {sheet_id}"));
        }
        if let Some(layer) = self.hits.active_layer {
            lines.push(format!("- Active copper layer: {}", layer.name()));
        }
        if !self.hits.visible_layers.is_empty() {
            let names: Vec<String> = self.hits.visible_layers.iter().map(|l| l.name()).collect();
            lines.push(format!("- Visible copper layers: {}", names.join(", ")));
        }
        if let Some(pick) = &self.three_d_pick {
            lines.push(format!(
                "- 3D pick: node_key=`{}` local_pos_mm=[{:.3}, {:.3}, {:.3}] normal_dir=[{:.3}, {:.3}, {:.3}]",
                pick.node_key,
                pick.local_pos_mm[0],
                pick.local_pos_mm[1],
                pick.local_pos_mm[2],
                pick.normal_dir[0],
                pick.normal_dir[1],
                pick.normal_dir[2],
            ));
        }
        if !self.hits.instances.is_empty() {
            let items: Vec<String> = self
                .hits
                .instances
                .iter()
                .map(|i| format!("{} (instance:{})", i.designator, i.id))
                .collect();
            lines.push(format!("- Instances: {}", items.join(", ")));
        }
        if !self.nearby_footprints.is_empty() {
            lines.push("- Nearest placed footprints:".into());
            for fp in &self.nearby_footprints {
                lines.push(format!(
                    "  - {} (instance:{}) at ({:.2}, {:.2}) mm on {} ({:.2} mm away)",
                    fp.designator, fp.instance_id, fp.x_mm, fp.y_mm, fp.layer, fp.distance_mm
                ));
            }
        }
        if !self.hits.pins.is_empty() {
            let items: Vec<String> = self
                .hits
                .pins
                .iter()
                .map(|p| match &p.net_name {
                    Some(net) => format!("{}.{} (net:{})", p.designator, p.terminal.0, net),
                    None => format!("{}.{}", p.designator, p.terminal.0),
                })
                .collect();
            lines.push(format!("- Pins: {}", items.join(", ")));
        }
        if !self.hits.pads.is_empty() {
            let items: Vec<String> = self
                .hits
                .pads
                .iter()
                .map(|p| match &p.net_name {
                    Some(net) => format!("{}.pad#{} (net:{})", p.designator, p.pad.0, net),
                    None => format!("{}.pad#{}", p.designator, p.pad.0),
                })
                .collect();
            lines.push(format!("- Pads: {}", items.join(", ")));
        }
        if !self.hits.wires.is_empty() {
            lines.push(format!("- Wire IDs: {:?}", self.hits.wires));
        }
        if !self.hits.labels.is_empty() {
            let items: Vec<String> = self
                .hits
                .labels
                .iter()
                .map(|l| format!("{} (label:{})", l.name, l.id))
                .collect();
            lines.push(format!("- Labels: {}", items.join(", ")));
        }
        if !self.hits.tracks.is_empty() {
            lines.push(format!("- Track IDs: {:?}", self.hits.tracks));
        }
        if !self.hits.vias.is_empty() {
            lines.push(format!("- Via IDs: {:?}", self.hits.vias));
        }
        if !self.hits.fills.is_empty() {
            lines.push(format!("- Fill IDs: {:?}", self.hits.fills));
        }
        if !self.hits.keepouts.is_empty() {
            lines.push(format!("- Keepout IDs: {:?}", self.hits.keepouts));
        }
        if !self.hits.board_edges.is_empty() {
            lines.push(format!(
                "- Board edges: {}",
                self.hits.board_edges.join(", ")
            ));
        }
        if !self.hits.nets.is_empty() {
            let items: Vec<String> = self
                .hits
                .nets
                .iter()
                .map(|n| format!("{} (net:{})", n.name, n.id))
                .collect();
            lines.push(format!("- Nets: {}", items.join(", ")));
        }
        if !self.hits.findings.is_empty() {
            lines.push("- Active findings in region:".into());
            for f in &self.hits.findings {
                lines.push(format!("  - [{}] {}", f.code, f.message));
            }
        }
        if self.png_bytes.is_some() {
            lines.push(format!(
                "- Image: cropped viewport PNG attached immediately after this snapshot (#{}).",
                self.id
            ));
        }
        lines.join("\n")
    }

    /// Encode the optional cropped PNG bytes as a provider-neutral [`Part::Image`].
    pub fn to_image_part(&self) -> Option<Part> {
        let bytes = self.png_bytes.as_ref()?;
        if bytes.is_empty() || bytes.len() > MAX_SNAPSHOT_PNG_BYTES {
            return None;
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Some(Part::Image {
            image: Image {
                media_type: "image/png".to_owned(),
                data: encoded,
            },
        })
    }
}

fn clamp_png(png_bytes: Option<Vec<u8>>) -> Option<Vec<u8>> {
    png_bytes.filter(|b| !b.is_empty() && b.len() <= MAX_SNAPSHOT_PNG_BYTES)
}

/// Append structured spatial context and optional PNG [`Part::Image`] blocks
/// for every ephemeral snapshot queued into a chat turn.
pub fn append_snapshots_to_parts(parts: &mut Vec<Part>, snapshots: &[ChatSnapshotAttachment]) {
    if snapshots.is_empty() {
        return;
    }
    let mut header = String::from(
        "Ephemeral spatial spot snapshots attached to this turn (session-only; not stored in the project file):\n",
    );
    for snap in snapshots {
        header.push('\n');
        header.push_str(&snap.structured_context());
        header.push('\n');
    }
    parts.push(Part::text(header));
    for snap in snapshots {
        if let Some(img) = snap.to_image_part() {
            parts.push(img);
        }
    }
}

/// Build the complete user-turn [`Vec<Part>`] combining the person's text with
/// any queued ephemeral spatial snapshots.
pub fn build_turn_parts(user_text: String, snapshots: &[ChatSnapshotAttachment]) -> Vec<Part> {
    let mut parts = vec![Part::text(user_text)];
    append_snapshots_to_parts(&mut parts, snapshots);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatConfig, End, Tools, turn};
    use crate::model::{
        Budget, Message, ModelBackend, ModelProfile, ModelReply, ModelRequest, StopReason,
    };
    use crate::usage::Usage;
    use sparksmith_core::spatial::{SpatialQuery, query_pcb};
    use sparksmith_core::units::PointNm;
    use sparksmith_core::{CopperLayer, Engine};
    use std::sync::atomic::AtomicBool;

    /// Minimal valid 1x1 transparent PNG bytes.
    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    struct RecordingBackend {
        captured: Vec<Vec<Message>>,
    }

    impl ModelBackend for RecordingBackend {
        fn label(&self) -> String {
            "recording".into()
        }

        fn send(&mut self, request: &ModelRequest<'_>) -> crate::Result<ModelReply> {
            self.captured.push(request.messages.to_vec());
            Ok(ModelReply {
                model: "test-vision".into(),
                content: vec![Part::text("Checked snapshot #1 and #2.")],
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                usage_estimated: false,
                relay_meta: None,
            })
        }

        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> crate::Result<Option<u64>> {
            Ok(None)
        }
    }

    struct NoopTools;
    impl Tools for NoopTools {
        fn call(&mut self, _verb: &str, _input: &serde_json::Value) -> serde_json::Value {
            serde_json::json!({"ok": true, "result": {}})
        }
    }

    #[test]
    fn ephemeral_chat_snapshots_reach_model_context_and_leave_project_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::default();
        let before_json = serde_json::to_vec(engine.project())?;

        // Snapshot #1: PCB 2D rectangle near bottom-left board edges with PNG bytes.
        let hits1 = query_pcb(
            engine.project(),
            SpatialQuery::rect_normalized(
                PointNm::from_mm_f64_rounded([-0.5, -0.5])?,
                PointNm::from_mm_f64_rounded([5.0, 5.0])?,
            ),
            Some(CopperLayer::Top),
            &[CopperLayer::Top, CopperLayer::Bottom],
            0.5,
            Some(&[]),
        );
        let snap1 = ChatSnapshotAttachment::from_2d_hits(1, hits1, Some(TINY_PNG.to_vec()));

        // Snapshot #2: 3D connector pick without PNG bytes.
        let pick2 = ThreeDSpatialPick {
            node_key: "ic__J1".into(),
            local_pos_mm: [12.5, 4.0, 1.6],
            normal_dir: [0.0, 0.0, 1.0],
        };
        let snap2 = ChatSnapshotAttachment::from_3d_pick(
            2,
            pick2,
            SpatialHits::empty(
                SpatialView::ThreeD,
                SpatialQuery::Point(PointNm::from_mm_f64_rounded([12.5, 4.0])?),
            ),
            None,
        );

        let user_parts = build_turn_parts(
            "Move #1 clear of #2 and clean up this spot.".into(),
            &[snap1.clone(), snap2.clone()],
        );

        let chat_lib = crate::chat::ChatLibrary::locate()?;
        let mut profile = ModelProfile::openai_compatible("test-vision", 128_000);
        profile.capabilities.vision = true;
        let config = ChatConfig::new(&chat_lib, profile, Budget::default())?;
        let mut backend = RecordingBackend {
            captured: Vec::new(),
        };
        let mut history = Vec::new();
        let mut tools = NoopTools;
        let cancel = AtomicBool::new(false);
        let outcome = turn(
            &config,
            &mut backend,
            &mut history,
            user_parts,
            &mut tools,
            &mut |_| {},
            &cancel,
        );
        assert_eq!(outcome.end, End::Answered);
        assert_eq!(backend.captured.len(), 1);
        let sent_user = &backend.captured[0][0];

        // Verify structured CAD context for both #1 and #2 AND the PNG image block reached the model!
        let combined_text: String = sent_user
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(combined_text.contains("Spatial Snapshot #1 (PCB 2D)"));
        assert!(combined_text.contains("Board edges: bottom, left"));
        assert!(combined_text.contains("Spatial Snapshot #2 (3D)"));
        assert!(combined_text.contains("node_key=`ic__J1`"));

        let image_parts: Vec<&Image> = sent_user
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Image { image } => Some(image),
                _ => None,
            })
            .collect();
        assert_eq!(
            image_parts.len(),
            1,
            "PNG snapshot #1 should produce 1 image block"
        );
        assert_eq!(image_parts[0].media_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD.decode(&image_parts[0].data)?;
        assert_eq!(decoded, TINY_PNG);

        // Critical persistence invariant: Project is byte-for-byte unchanged!
        let after_json = serde_json::to_vec(engine.project())?;
        assert_eq!(
            before_json, after_json,
            "ephemeral ChatSnapshotAttachment must never mutate Project"
        );
        Ok(())
    }
}
