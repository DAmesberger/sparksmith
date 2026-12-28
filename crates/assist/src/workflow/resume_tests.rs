use super::*;
use crate::model::{ModelBackend, ModelReply, ModelRequest, Part, StopReason};
use crate::run::RunConfig;
use crate::workflow::control::{ControlAnswer, ControlCard};
use crate::workflow::event::{RunEnd, WorkflowEvent};
use crate::workflow::runner::{self, Person, WorkflowRun};
use crate::workflow::{Loaded, Source, load};
use crate::{AssistLibrary, Error};
use serde_json::json;
use sparksmith_automation::Session;
use sparksmith_core::ids::TerminalId;
use sparksmith_core::library::{Outline, Segment};
use sparksmith_core::model::floorplan::{AreaUse, LayerMap, PlanArea};
use sparksmith_core::model::{CopperLayer, Fill};
use sparksmith_core::units::PointNm;
use sparksmith_core::{Engine, Project};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn shipped_build_board() -> Fallible<Loaded> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../library/assist/workflows/build-board");
    Ok(load::load_folder(&dir, Source::Shipped)?)
}

/// A 0-ERC demo engine: starts from `Engine::demo()` (which leaves R1.1 and R2.2
/// unconnected) and marks those two unused ends as `no_connect` so every terminal
/// is electrically accounted for and the schematic passes ERC cleanly.
fn clean_demo_engine() -> Fallible<Engine> {
    let mut engine = Engine::demo()?;
    let mut file = engine.to_file();
    if let Some(first) = file.project.instances.get_mut(0) {
        first.no_connect.insert(TerminalId(1));
    }
    if let Some(second) = file.project.instances.get_mut(1) {
        second.no_connect.insert(TerminalId(2));
    }
    engine.replace_document(file)?;
    Ok(engine)
}

fn clean_demo_project() -> Fallible<Project> {
    Ok(clean_demo_engine()?.project().clone())
}

/// Build a Stage-6 (100% placed, 100% routed, 0 ERC, 0 DRC) project using the
/// real autorouter on `clean_demo_engine()`.
fn fully_routed_demo_project() -> Fallible<Project> {
    let engine = clean_demo_engine()?;
    let rev = engine.revision();
    let mut session = Session::new(engine);
    let reply = session.dispatch(json!({
        "command": "layout.autoroute",
        "params": {"expected_revision": rev}
    }));
    if reply["ok"] != true {
        return Err(format!("demo autoroute failed: {reply}").into());
    }
    Ok(session.engine().project().clone())
}

#[test]
fn analyzes_all_six_board_progression_states_accurately() -> Fallible {
    // Stage 1: Empty / 0 instances -> requirements_and_parts
    let empty = Engine::default();
    let s1 = analyze_engine_progress(&empty);
    assert!(s1.is_empty_board);
    assert_eq!(s1.recommended_step, STAGE_REQUIREMENTS_AND_PARTS);
    assert_eq!(s1.recommended_title, "Stage 1 · Requirements & parts");
    assert_eq!(s1.stage_statuses.len(), 6);
    assert_eq!(s1.stage_statuses[0].state, StageProgress::Current);
    assert_eq!(s1.stage_statuses[1].state, StageProgress::Pending);

    // Stage 2a: Has instances, 0 nets -> schematic_and_erc
    let mut parts_only = clean_demo_project()?;
    parts_only.nets.clear();
    parts_only.wires.clear();
    let s2_no_nets = analyze_board_progress(&parts_only);
    assert!(!s2_no_nets.is_empty_board);
    assert_eq!(s2_no_nets.recommended_step, STAGE_SCHEMATIC_AND_ERC);
    assert_eq!(s2_no_nets.recommended_title, "Stage 2 · Schematic & ERC");
    assert_eq!(s2_no_nets.stage_statuses[0].state, StageProgress::Complete);
    assert_eq!(s2_no_nets.stage_statuses[1].state, StageProgress::Current);
    assert!(
        s2_no_nets.detected_summary.contains("0 nets"),
        "{}",
        s2_no_nets.detected_summary
    );

    // Stage 2b: Unmodified `Engine::demo()` has unconnected terminals (ERC errors) -> schematic_and_erc
    let raw_demo = Engine::demo()?;
    let s2_erc = analyze_engine_progress(&raw_demo);
    assert_eq!(s2_erc.recommended_step, STAGE_SCHEMATIC_AND_ERC);
    assert!(
        s2_erc.detected_summary.contains("ERC error"),
        "{}",
        s2_erc.detected_summary
    );

    // Stage 2c: Has instances & nets, but unplaced schematic symbol -> schematic_and_erc
    let mut unplaced_sym = clean_demo_project()?;
    unplaced_sym.occurrences.pop();
    let s2_unplaced_sym = analyze_board_progress(&unplaced_sym);
    assert_eq!(s2_unplaced_sym.recommended_step, STAGE_SCHEMATIC_AND_ERC);
    assert!(
        s2_unplaced_sym.detected_summary.contains("unplaced symbol"),
        "{}",
        s2_unplaced_sym.detected_summary
    );

    // Stage 3: Clean 0-ERC schematic, no floorplan, unplaced PCB parts -> floorplan_anchor_lock
    let mut clean_sch = clean_demo_project()?;
    clean_sch.placements.clear();
    let s3 = analyze_board_progress(&clean_sch);
    assert_eq!(s3.recommended_step, STAGE_FLOORPLAN_ANCHOR_LOCK);
    assert_eq!(s3.recommended_title, "Stage 3 · Floorplan & anchor lock");
    assert_eq!(s3.stage_statuses[0].state, StageProgress::Complete);
    assert_eq!(s3.stage_statuses[1].state, StageProgress::Complete);
    assert_eq!(s3.stage_statuses[2].state, StageProgress::Current);
    assert!(
        s3.detected_summary.contains("0 ERC") && s3.detected_summary.contains("no floorplan yet"),
        "{}",
        s3.detected_summary
    );
    assert!(
        s3.synthesized_earlier_steps
            .contains_key(STAGE_REQUIREMENTS_AND_PARTS)
    );
    assert!(
        s3.synthesized_earlier_steps
            .contains_key(STAGE_SCHEMATIC_AND_ERC)
    );

    // Stage 4a: Locked anchor exists, still has unplaced PCB part -> placement_picker
    let mut locked_anchor = clean_demo_project()?;
    locked_anchor.placements.truncate(1);
    if let Some(first) = locked_anchor.placements.first_mut() {
        first.locked = true;
    }
    let s4_anchor = analyze_board_progress(&locked_anchor);
    assert_eq!(s4_anchor.recommended_step, STAGE_PLACEMENT_PICKER);
    assert_eq!(s4_anchor.recommended_title, "Stage 4 · 3-option placement");
    assert_eq!(s4_anchor.stage_statuses[2].state, StageProgress::Complete);
    assert_eq!(s4_anchor.stage_statuses[3].state, StageProgress::Current);
    assert!(
        s4_anchor.detected_summary.contains("1/2 placed"),
        "{}",
        s4_anchor.detected_summary
    );

    // Stage 4b: Floorplan area committed (no locked placements yet), unplaced parts -> placement_picker
    let mut fp_area = clean_sch.clone();
    fp_area.floorplan.layers.push(LayerMap {
        layer: CopperLayer::Top,
        corners: Vec::new(),
        edges: Vec::new(),
        areas: vec![PlanArea {
            id: 900,
            name: "Analog".into(),
            boundary: Vec::new(),
            holes: Vec::new(),
            uses: vec![AreaUse::Parts],
            function: None,
            members: Default::default(),
            pour_net: None,
            purpose: String::new(),
            rationale: None,
        }],
        corridors: Vec::new(),
    });
    let s4_area = analyze_board_progress(&fp_area);
    assert_eq!(s4_area.recommended_step, STAGE_PLACEMENT_PICKER);

    // Stage 5a: All placed, 1 open net -> autoroute_repair
    let placed_unrouted = clean_demo_project()?;
    let s5_open = analyze_board_progress(&placed_unrouted);
    assert_eq!(s5_open.recommended_step, STAGE_AUTOROUTE_REPAIR);
    assert_eq!(s5_open.recommended_title, "Stage 5 · Autoroute & repair");
    assert_eq!(s5_open.stage_statuses[3].state, StageProgress::Complete);
    assert_eq!(s5_open.stage_statuses[4].state, StageProgress::Current);
    assert!(
        s5_open.detected_summary.contains("1 open net"),
        "{}",
        s5_open.detected_summary
    );

    // Stage 5b: All placed & routed, but uncomputed copper fill -> autoroute_repair
    let mut stale_fill = fully_routed_demo_project()?;
    let net_id = stale_fill
        .nets
        .first()
        .map(|n| n.id)
        .ok_or("demo has no net")?;
    let fill_id = stale_fill.next_id + 1;
    stale_fill.next_id = fill_id + 1;
    stale_fill.fills.push(Fill {
        id: fill_id,
        name: "GND pour".into(),
        net: Some(net_id),
        layer: CopperLayer::Bottom,
        region: Default::default(),
        outline: Outline {
            start: PointNm::from_mm_f64_rounded([2.0, 2.0])?,
            segments: vec![
                Segment::Line {
                    to: PointNm::from_mm_f64_rounded([20.0, 2.0])?,
                },
                Segment::Line {
                    to: PointNm::from_mm_f64_rounded([20.0, 15.0])?,
                },
                Segment::Line {
                    to: PointNm::from_mm_f64_rounded([2.0, 15.0])?,
                },
                Segment::Line {
                    to: PointNm::from_mm_f64_rounded([2.0, 2.0])?,
                },
            ],
        },
        priority: 0,
        settings: Default::default(),
        locked: false,
        computed: None,
    });
    let s5_fill = analyze_board_progress(&stale_fill);
    assert_eq!(s5_fill.recommended_step, STAGE_AUTOROUTE_REPAIR);
    assert!(
        s5_fill.detected_summary.contains("uncomputed fill"),
        "{}",
        s5_fill.detected_summary
    );

    // Stage 6: All placed, 100% routed, 0 DRC, 0 stale fills -> visual_critique_fab
    let routed = fully_routed_demo_project()?;
    let s6 = analyze_board_progress(&routed);
    assert_eq!(s6.recommended_step, STAGE_VISUAL_CRITIQUE_FAB);
    assert_eq!(s6.recommended_title, "Stage 6 · Visual critique & fab");
    for stage in &s6.stage_statuses[..5] {
        assert_eq!(stage.state, StageProgress::Complete, "{}", stage.step_id);
    }
    assert_eq!(s6.stage_statuses[5].state, StageProgress::Current);
    assert!(
        s6.detected_summary.contains("1/1 routed") && s6.detected_summary.contains("0 DRC"),
        "{}",
        s6.detected_summary
    );

    Ok(())
}

#[test]
fn detects_natural_language_continuation_intents_without_false_positives() {
    assert_eq!(
        detect_continue_intent("continue building this board"),
        Some(StartStep::AutoDetect)
    );
    assert_eq!(
        detect_continue_intent("resume build-board"),
        Some(StartStep::AutoDetect)
    );
    assert_eq!(
        detect_continue_intent("analyze board and continue"),
        Some(StartStep::AutoDetect)
    );
    assert_eq!(
        detect_continue_intent("continue from schematic"),
        Some(StartStep::Stage(STAGE_SCHEMATIC_AND_ERC.into()))
    );
    assert_eq!(
        detect_continue_intent("continue from floorplan"),
        Some(StartStep::Stage(STAGE_FLOORPLAN_ANCHOR_LOCK.into()))
    );
    assert_eq!(
        detect_continue_intent("continue build-board from placement"),
        Some(StartStep::Stage(STAGE_PLACEMENT_PICKER.into()))
    );
    assert_eq!(
        detect_continue_intent("analyze board and finish routing"),
        Some(StartStep::Stage(STAGE_AUTOROUTE_REPAIR.into()))
    );
    assert_eq!(
        detect_continue_intent("continue from stage 6"),
        Some(StartStep::Stage(STAGE_VISUAL_CRITIQUE_FAB.into()))
    );
    assert_eq!(
        detect_continue_intent("continue from visual critique"),
        Some(StartStep::Stage(STAGE_VISUAL_CRITIQUE_FAB.into()))
    );

    // Non-triggers: questions, bare "continue", narrow edits.
    assert_eq!(detect_continue_intent("continue"), None);
    assert_eq!(detect_continue_intent("why did ERC fail?"), None);
    assert_eq!(detect_continue_intent("how do I continue routing?"), None);
    assert_eq!(detect_continue_intent("move R1 2mm left"), None);
    assert_eq!(detect_continue_intent("what is the floorplan"), None);
}

enum ScriptedAction {
    Apply {
        operations: Value,
    },
    StepResult {
        step: String,
        result: Value,
    },
}

/// Scripted backend that records the initial user prompt of each model step and
/// replays deterministic `apply` / `assist.step_result` tool calls.
struct RecordingStageBackend {
    stage_prompts: Vec<String>,
    calls: usize,
    actions: Vec<ScriptedAction>,
    expected_revision: u64,
}

impl ModelBackend for RecordingStageBackend {
    fn label(&self) -> String {
        "recording-stage-backend".into()
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> crate::Result<ModelReply> {
        // Track the live document revision from any prior `apply` ToolResult.
        for msg in request.messages {
            for part in &msg.content {
                if let Part::ToolResult { text, .. } = part
                    && let Ok(val) = serde_json::from_str::<Value>(text)
                    && let Some(rev) = val["result"]["revision"]
                        .as_u64()
                        .or_else(|| val["revision"].as_u64())
                {
                    self.expected_revision = rev;
                }
            }
        }
        // Record only the initial user message of each new model step.
        if request.messages.len() == 1 {
            let user_prompt = request
                .messages
                .iter()
                .filter_map(|m| {
                    m.content.iter().find_map(|p| match p {
                        Part::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                })
                .next()
                .unwrap_or_default();
            self.stage_prompts.push(user_prompt);
        }
        let Some(action) = self.actions.get(self.calls) else {
            return Err(Error::Config("no more scripted stage actions".into()));
        };
        self.calls += 1;
        let (name, input) = match action {
            ScriptedAction::Apply { operations } => (
                "apply".to_owned(),
                json!({
                    "expected_revision": self.expected_revision,
                    "operations": operations,
                }),
            ),
            ScriptedAction::StepResult { step, result } => (
                "query".to_owned(),
                json!({
                    "name": "assist.step_result",
                    "params": {
                        "step": step,
                        "result": result
                    }
                }),
            ),
        };
        Ok(ModelReply {
            model: "test-model".into(),
            content: vec![Part::ToolCall {
                id: format!("call_{}", self.calls),
                name,
                input,
                malformed: None,
                replay: None,
            }],
            stop: StopReason::ToolCalls,
            usage: Default::default(),
            usage_estimated: false,
            relay_meta: None,
        })
    }

    fn count_prompt_tokens(&mut self, _request: &ModelRequest<'_>) -> crate::Result<Option<u64>> {
        Ok(None)
    }
}

#[derive(Default)]
struct CapturingPerson {
    events: Vec<WorkflowEvent>,
}

impl Person for CapturingPerson {
    fn event(&mut self, event: &WorkflowEvent) {
        self.events.push(event.clone());
    }
    fn answer(&mut self, _step: &str, _cards: &[ControlCard]) -> Option<ControlAnswer> {
        None
    }
}

fn test_run_config() -> Fallible<RunConfig> {
    let shipped = AssistLibrary::locate()?;
    Ok(RunConfig::shipped_default(&shipped)?)
}

#[test]
fn workflow_run_auto_detect_skips_completed_stages_and_synthesizes_context() -> Fallible {
    let loaded = shipped_build_board()?;
    let config = test_run_config()?;

    // Prepare a Stage-3 board (clean 0-ERC schematic, no floorplan, unplaced PCB parts).
    let mut engine = clean_demo_engine()?;
    let mut file = engine.to_file();
    file.project.placements.clear();
    engine.replace_document(file)?;
    let initial_rev = engine.revision();
    let inst_ids: Vec<u64> = engine.project().instances.iter().map(|i| i.id).collect();
    if inst_ids.len() < 2 {
        return Err("expected 2 instances in clean demo".into());
    }
    let mut session = Session::new(engine);

    let mut backend = RecordingStageBackend {
        stage_prompts: Vec::new(),
        calls: 0,
        expected_revision: initial_rev,
        actions: vec![
            // Stage 3: floorplan_anchor_lock
            ScriptedAction::StepResult {
                step: STAGE_FLOORPLAN_ANCHOR_LOCK.into(),
                result: json!({"summary": "Committed floorplan & locked anchors"}),
            },
            // Stage 4: placement_picker places both parts so board-state exit guard passes
            ScriptedAction::Apply {
                operations: json!([
                    {"op": "layout.place", "params": {"instance": inst_ids[0], "position": [8.0, 8.0], "rotation_deg": 0.0, "layer": "top"}},
                    {"op": "layout.place", "params": {"instance": inst_ids[1], "position": [16.0, 8.0], "rotation_deg": 0.0, "layer": "top"}}
                ]),
            },
            ScriptedAction::StepResult {
                step: STAGE_PLACEMENT_PICKER.into(),
                result: json!({"summary": "Committed Option A placement"}),
            },
            // Stage 5: autoroute_repair routes copper so board-state exit guard passes
            ScriptedAction::Apply {
                operations: json!([
                    {"op": "layout.autoroute", "params": {}}
                ]),
            },
            ScriptedAction::StepResult {
                step: STAGE_AUTOROUTE_REPAIR.into(),
                result: json!({"summary": "Routed 1/1 nets cleanly"}),
            },
            // Stage 6: visual_critique_fab
            ScriptedAction::StepResult {
                step: STAGE_VISUAL_CRITIQUE_FAB.into(),
                result: json!({"summary": "Visual critique passed; fab ready"}),
            },
        ],
    };
    let mut person = CapturingPerson::default();

    // Pass empty inputs (no `brief`): runner must synthesize a grounded default brief!
    let outcome = runner::run_workflow(
        WorkflowRun {
            loaded: &loaded,
            inputs: Map::new(),
            grant: sparksmith_automation::Grant::default(),
            config: &config,
            start_step: Some(StartStep::AutoDetect),
        },
        &mut backend,
        &mut session,
        &mut person,
        &AtomicBool::new(false),
    )?;

    assert_eq!(outcome.end, RunEnd::Done, "outcome: {outcome:?}");
    assert_eq!(
        backend.stage_prompts.len(),
        4,
        "should run only Stages 3..=6 (skipping Stages 1 and 2)"
    );

    // Verify skipped Stage 1 & 2 emitted StepDone with SKIPPED_SUMMARY_PREFIX.
    let skipped_events: Vec<(&str, &str)> = person
        .events
        .iter()
        .filter_map(|ev| match ev {
            WorkflowEvent::StepDone { step, summary, .. }
                if summary.starts_with(SKIPPED_SUMMARY_PREFIX) =>
            {
                Some((step.as_str(), summary.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(skipped_events.len(), 3, "{skipped_events:?}");
    assert_eq!(skipped_events[0].0, "data_collection");
    assert_eq!(skipped_events[1].0, STAGE_REQUIREMENTS_AND_PARTS);
    assert_eq!(skipped_events[2].0, STAGE_SCHEMATIC_AND_ERC);

    // Verify Stage 3's model prompt received synthesized earlier-stage results AND synthesized brief!
    let stage3_prompt = backend
        .stage_prompts
        .first()
        .ok_or("missing Stage 3 prompt")?;
    assert!(
        stage3_prompt.contains("Floorplan & anchor lock"),
        "{stage3_prompt}"
    );
    assert!(
        stage3_prompt.contains("### requirements_and_parts"),
        "missing synthesized stage 1 in prompt: {stage3_prompt}"
    );
    assert!(
        stage3_prompt.contains("### schematic_and_erc"),
        "missing synthesized stage 2 in prompt: {stage3_prompt}"
    );
    assert!(
        stage3_prompt.contains("Continue existing board"),
        "missing synthesized default brief: {stage3_prompt}"
    );

    // Verify final `summary` result populated earlier steps from synthesized context.
    let summary = outcome
        .results
        .get("summary")
        .ok_or("missing summary result")?;
    assert!(
        summary["Requirements & parts"]
            .as_str()
            .is_some_and(|s| s.contains("2 parts")),
        "summary: {summary}"
    );
    assert!(
        summary["Schematic & ERC"]
            .as_str()
            .is_some_and(|s| s.contains("0 ERC")),
        "summary: {summary}"
    );
    Ok(())
}

#[test]
fn workflow_run_manual_stage_override_skips_to_requested_stage_and_rejects_invalid() -> Fallible {
    let loaded = shipped_build_board()?;
    let config = test_run_config()?;

    // Manual override to Stage 5 (`autoroute_repair`) on placed clean demo board.
    let engine = clean_demo_engine()?;
    let initial_rev = engine.revision();
    let mut session = Session::new(engine);
    let mut backend = RecordingStageBackend {
        stage_prompts: Vec::new(),
        calls: 0,
        expected_revision: initial_rev,
        actions: vec![
            ScriptedAction::Apply {
                operations: json!([
                    {"op": "layout.autoroute", "params": {}}
                ]),
            },
            ScriptedAction::StepResult {
                step: STAGE_AUTOROUTE_REPAIR.into(),
                result: json!({"summary": "Autorouted demo net cleanly"}),
            },
            ScriptedAction::StepResult {
                step: STAGE_VISUAL_CRITIQUE_FAB.into(),
                result: json!({"summary": "Fab check complete"}),
            },
        ],
    };
    let mut person = CapturingPerson::default();
    let mut inputs = Map::new();
    inputs.insert(
        "brief".into(),
        json!("Use 0.25mm traces and keep bottom plane solid"),
    );

    let outcome = runner::run_workflow(
        WorkflowRun {
            loaded: &loaded,
            inputs,
            grant: sparksmith_automation::Grant::default(),
            config: &config,
            start_step: Some(StartStep::Stage(STAGE_AUTOROUTE_REPAIR.into())),
        },
        &mut backend,
        &mut session,
        &mut person,
        &AtomicBool::new(false),
    )?;
    assert_eq!(outcome.end, RunEnd::Done, "outcome: {outcome:?}");
    assert_eq!(
        backend.stage_prompts.len(),
        2,
        "should run only Stages 5 and 6"
    );

    // User's custom steering brief must be preserved verbatim.
    let stage5_prompt = backend
        .stage_prompts
        .first()
        .ok_or("missing stage 5 prompt")?;
    assert!(
        stage5_prompt.contains("Use 0.25mm traces and keep bottom plane solid"),
        "{stage5_prompt}"
    );
    assert!(
        stage5_prompt.contains("### placement_picker"),
        "Stage 5 prompt should include synthesized placement_picker: {stage5_prompt}"
    );

    // Invalid stage ID must fail before opening a turn or emitting events.
    let mut bad_session = Session::new(clean_demo_engine()?);
    let before_rev = bad_session.engine().revision();
    let mut bad_backend = RecordingStageBackend {
        stage_prompts: Vec::new(),
        calls: 0,
        expected_revision: before_rev,
        actions: Vec::new(),
    };
    let mut bad_person = CapturingPerson::default();
    let err = runner::run_workflow(
        WorkflowRun {
            loaded: &loaded,
            inputs: Map::new(),
            grant: sparksmith_automation::Grant::default(),
            config: &config,
            start_step: Some(StartStep::Stage("not_a_real_stage".into())),
        },
        &mut bad_backend,
        &mut bad_session,
        &mut bad_person,
        &AtomicBool::new(false),
    )
    .err()
    .ok_or("expected invalid stage ID to fail")?;
    assert!(err.to_string().contains("not_a_real_stage"), "{err}");
    assert_eq!(bad_session.engine().revision(), before_rev);
    assert!(bad_person.events.is_empty());
    Ok(())
}
