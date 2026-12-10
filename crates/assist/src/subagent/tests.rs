use super::*;
use crate::chat::{self, ChatConfig, ChatLibrary, End, Tools};
use crate::model::{ModelReply, ModelRequest};
use crate::usage::Usage;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn make_reply(content: Vec<Part>, stop: StopReason) -> ModelReply {
    ModelReply {
        model: "scripted".into(),
        content,
        stop,
        usage: Usage {
            input_tokens: 50,
            output_tokens: 20,
            ..Usage::default()
        },
        usage_estimated: false,
        relay_meta: None,
    }
}

fn text_reply(text: &str) -> ModelReply {
    make_reply(vec![Part::text(text)], StopReason::EndTurn)
}

fn tool_call_part(id: &str, name: &str, input: Value) -> Part {
    Part::ToolCall {
        id: id.into(),
        name: name.into(),
        input,
        malformed: None,
        replay: None,
    }
}

/// Scripted backend recording every request's harness headers and tool names.
struct RecordingBackend {
    replies: VecDeque<ModelReply>,
    seen_harness: Arc<Mutex<Vec<HarnessHeaders>>>,
    seen_tools: Arc<Mutex<Vec<Vec<String>>>>,
    current_harness: HarnessHeaders,
    delay: Duration,
    active_counter: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
}

impl RecordingBackend {
    fn new(
        replies: impl IntoIterator<Item = ModelReply>,
        seen_harness: Arc<Mutex<Vec<HarnessHeaders>>>,
        seen_tools: Arc<Mutex<Vec<Vec<String>>>>,
    ) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            seen_harness,
            seen_tools,
            current_harness: HarnessHeaders::default(),
            delay: Duration::ZERO,
            active_counter: None,
        }
    }
}

impl ModelBackend for RecordingBackend {
    fn label(&self) -> String {
        "recording-subagent".into()
    }

    fn set_harness_headers(&mut self, headers: HarnessHeaders) {
        self.current_harness = headers;
    }

    fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
        Ok(None)
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
        self.stream(request, &mut |_| {}, &AtomicBool::new(false))
    }

    fn stream(
        &mut self,
        request: &ModelRequest<'_>,
        _deltas: &mut dyn FnMut(crate::model::Delta),
        cancel: &AtomicBool,
    ) -> Result<ModelReply> {
        if let Some((active, peak)) = &self.active_counter {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = peak.fetch_max(now, Ordering::SeqCst);
        }
        if let Ok(mut guard) = self.seen_harness.lock() {
            guard.push(self.current_harness.clone());
        }
        if let Ok(mut guard) = self.seen_tools.lock() {
            guard.push(request.tools.iter().map(|t| t.name.clone()).collect());
        }
        if !self.delay.is_zero() {
            let deadline = Instant::now() + self.delay;
            while Instant::now() < deadline {
                if cancel.load(Ordering::Relaxed) {
                    if let Some((active, _)) = &self.active_counter {
                        let _ = active.fetch_sub(1, Ordering::SeqCst);
                    }
                    return Ok(make_reply(Vec::new(), StopReason::Stopped));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if let Some((active, _)) = &self.active_counter {
            let _ = active.fetch_sub(1, Ordering::SeqCst);
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(make_reply(Vec::new(), StopReason::Stopped));
        }
        Ok(self
            .replies
            .pop_front()
            .unwrap_or_else(|| text_reply(r#"{"summary":"done"}"#)))
    }
}

fn demo_snapshot() -> Result<SubagentSnapshot> {
    let engine = Engine::demo().map_err(|e| Error::Config(e.to_string()))?;
    let library = ChatLibrary::locate()?;
    Ok(SubagentSnapshot {
        engine,
        grant: library.reach.grant(),
    })
}

fn parent_context(parent_run_id: &str) -> ParentContext {
    ParentContext {
        profile: ModelProfile::sparksmith_account(""),
        harness: HarnessHeaders {
            run_id: Some(parent_run_id.into()),
            agent_role: Some(AgentRole::Coordinator),
            turn: Some(1),
            autonomy: Some("guided".into()),
            ..HarnessHeaders::default()
        },
        phase: Some(DesignPhase::Routing),
        ai_mode: Some(AiPrivacyMode::EuHybrid),
        hub_project: Some("acme/demo".into()),
        max_turns_override: None,
    }
}

#[test]
fn safety_caps_validation_and_turn_clamping() {
    // Turn cap clamping: default 10, clamped to 8..=12.
    assert_eq!(resolve_turn_cap(None), 10);
    assert_eq!(resolve_turn_cap(Some(0)), 8);
    assert_eq!(resolve_turn_cap(Some(5)), 8);
    assert_eq!(resolve_turn_cap(Some(9)), 9);
    assert_eq!(resolve_turn_cap(Some(12)), 12);
    assert_eq!(resolve_turn_cap(Some(50)), 12);

    // Empty tasks refused.
    let empty = SpawnAgentsInput {
        tasks: Vec::new(),
        max_turns: None,
    };
    assert_eq!(
        validate_spawn_input(&empty).err().map(|(c, _)| c),
        Some("subagent.empty_tasks".into())
    );

    // Over MAX_FAN_OUT (7 tasks) refused.
    let seven = SpawnAgentsInput {
        tasks: (0..7)
            .map(|i| SubagentTaskSpec {
                id: format!("t-{i}"),
                role: AgentRole::Research,
                isolation: Isolation::ReadOnly,
                goal: "Check nets".into(),
                context_refs: Vec::new(),
            })
            .collect(),
        max_turns: None,
    };
    assert_eq!(
        validate_spawn_input(&seven).err().map(|(c, _)| c),
        Some("subagent.max_fan_out".into())
    );

    // Duplicate IDs refused.
    let dup = SpawnAgentsInput {
        tasks: vec![
            SubagentTaskSpec {
                id: "same".into(),
                role: AgentRole::Research,
                isolation: Isolation::ReadOnly,
                goal: "First".into(),
                context_refs: Vec::new(),
            },
            SubagentTaskSpec {
                id: "same".into(),
                role: AgentRole::Review,
                isolation: Isolation::ReadOnly,
                goal: "Second".into(),
                context_refs: Vec::new(),
            },
        ],
        max_turns: None,
    };
    assert_eq!(
        validate_spawn_input(&dup).err().map(|(c, _)| c),
        Some("subagent.duplicate_id".into())
    );

    // Coordinator role refused for subagent.
    let coord = SpawnAgentsInput {
        tasks: vec![SubagentTaskSpec {
            id: "bad-role".into(),
            role: AgentRole::Coordinator,
            isolation: Isolation::ReadOnly,
            goal: "Recurse".into(),
            context_refs: Vec::new(),
        }],
        max_turns: None,
    };
    assert_eq!(
        validate_spawn_input(&coord).err().map(|(c, _)| c),
        Some("subagent.invalid_role".into())
    );
}

#[test]
fn bounded_concurrency_max_4_and_max_depth_1_and_turn_cap() -> Fallible {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let seen_harness = Arc::new(Mutex::new(Vec::new()));
    let seen_tools = Arc::new(Mutex::new(Vec::new()));

    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let harness_c = Arc::clone(&seen_harness);
    let tools_c = Arc::clone(&seen_tools);

    // Every worker tries calling `spawn_agents` once (must be refused with subagent.max_depth),
    // then finishes with structured JSON.
    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            let mut backend = RecordingBackend::new(
                [
                    make_reply(
                        vec![tool_call_part(
                            "nested",
                            SPAWN_AGENTS_TOOL,
                            json!({"tasks": []}),
                        )],
                        StopReason::ToolCalls,
                    ),
                    text_reply(r#"{"summary":"finished safely","findings":["depth blocked"]}"#),
                ],
                Arc::clone(&harness_c),
                Arc::clone(&tools_c),
            );
            backend.delay = Duration::from_millis(25);
            backend.active_counter = Some((Arc::clone(&active_c), Arc::clone(&peak_c)));
            Ok(Box::new(backend))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };

    let tasks: Vec<Value> = (0..MAX_FAN_OUT)
        .map(|i| {
            json!({
                "id": format!("spec-{i}"),
                "role": "research",
                "isolation": "read_only",
                "goal": format!("Inspect net {i}")
            })
        })
        .collect();
    let mut events = Vec::new();
    let cancel = AtomicBool::new(false);
    let out = execute_spawn_agents(
        &json!({ "tasks": tasks }),
        &parent_context("parent-uuid-001"),
        &runtime,
        &mut |ev| events.push(ev),
        &cancel,
    );

    assert_eq!(out["ok"], true, "{out}");
    let decisions: Vec<AgentDecision> = serde_json::from_value(out["result"]["decisions"].clone())?;
    assert_eq!(decisions.len(), MAX_FAN_OUT);
    assert!(
        decisions
            .iter()
            .all(|d| d.status == SubagentStatus::Completed)
    );

    // Peak concurrency is strictly bounded by MAX_CONCURRENCY = 4, and actually parallel (> 1).
    let peak_seen = peak.load(Ordering::SeqCst);
    assert!(
        (2..=MAX_CONCURRENCY).contains(&peak_seen),
        "expected peak concurrency in 2..={MAX_CONCURRENCY}, got {peak_seen}"
    );

    // Every subagent received ZERO spawn_agents / apply_candidate tools (MAX_DEPTH = 1).
    let tool_lists = seen_tools.lock().map_err(|_| "lock poisoned")?;
    assert!(!tool_lists.is_empty());
    for list in tool_lists.iter() {
        assert!(!list.contains(&SPAWN_AGENTS_TOOL.to_owned()), "{list:?}");
        assert!(!list.contains(&APPLY_CANDIDATE_TOOL.to_owned()), "{list:?}");
    }

    // Every subagent carried X-Sparksmith-Parent-Run-Id = parent-uuid-001,
    // X-Sparksmith-Agent-Role = research, and its own fresh run_id != parent.
    let harnesses = seen_harness.lock().map_err(|_| "lock poisoned")?;
    for h in harnesses.iter() {
        assert_eq!(h.parent_run_id.as_deref(), Some("parent-uuid-001"));
        assert_eq!(h.agent_role, Some(AgentRole::Research));
        assert!(h.run_id.as_deref().is_some_and(|r| r != "parent-uuid-001"));
    }

    // Verify turn cap enforcement: a worker looping forever stops strictly at <= 12 turns.
    let loop_runtime = SubagentRuntime {
        connect: Arc::new(|| {
            // Queue 20 tool calls (more than MAX_SUBAGENT_TURNS = 12).
            let replies = (0..20).map(|i| {
                make_reply(
                    vec![tool_call_part(
                        &format!("c{i}"),
                        "query",
                        json!({"name": "project.issues"}),
                    )],
                    StopReason::ToolCalls,
                )
            });
            Ok(Box::new(RecordingBackend::new(
                replies,
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(Vec::new())),
            )))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };
    let capped = execute_spawn_agents(
        &json!({
            "tasks": [{"id": "loop", "role": "review", "isolation": "read_only", "goal": "Loop"}],
            "max_turns": 99
        }),
        &parent_context("parent-loop"),
        &loop_runtime,
        &mut |_| {},
        &AtomicBool::new(false),
    );
    let capped_decisions: Vec<AgentDecision> =
        serde_json::from_value(capped["result"]["decisions"].clone())?;
    assert_eq!(capped_decisions.len(), 1);
    assert_eq!(capped_decisions[0].turns_used, MAX_SUBAGENT_TURNS);
    Ok(())
}

#[test]
fn shared_cancel_token_stops_all_running_subagents_within_50ms() -> Fallible {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let active = Arc::new(AtomicUsize::new(0));
    let active_wait = Arc::clone(&active);
    let peak = Arc::new(AtomicUsize::new(0));
    let snap_engine = Engine::demo()?;
    let snap_grant = ChatLibrary::locate()?.reach.grant();

    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            let mut backend = RecordingBackend::new(
                [text_reply(r#"{"summary":"should not finish"}"#)],
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(Vec::new())),
            );
            backend.delay = Duration::from_secs(5);
            backend.active_counter = Some((Arc::clone(&active_c), Arc::clone(&peak_c)));
            Ok(Box::new(backend))
        }),
        snapshot: Arc::new(move || {
            Ok(SubagentSnapshot {
                engine: snap_engine.fork(),
                grant: snap_grant.clone(),
            })
        }),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };

    let trigger_handle = std::thread::spawn(move || {
        // Wait until all 4 workers are actively running in `stream()`, then cancel.
        let deadline = Instant::now() + Duration::from_secs(5);
        while active_wait.load(Ordering::SeqCst) < 4 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let cancel_at = Instant::now();
        cancel_trigger.store(true, Ordering::Relaxed);
        cancel_at
    });

    let tasks: Vec<Value> = (0..4)
        .map(|i| {
            json!({
                "id": format!("slow-{i}"),
                "role": "research",
                "isolation": "read_only",
                "goal": "Long task"
            })
        })
        .collect();
    let out = execute_spawn_agents(
        &json!({ "tasks": tasks }),
        &parent_context("parent-cancel"),
        &runtime,
        &mut |_| {},
        &cancel,
    );
    let finished_at = Instant::now();
    let cancel_at = trigger_handle.join().map_err(|_| "trigger panicked")?;
    let shutdown_ms = finished_at.saturating_duration_since(cancel_at).as_millis();
    assert!(
        shutdown_ms < 50,
        "expected subagents to cancel within 50ms, took {shutdown_ms}ms"
    );

    let decisions: Vec<AgentDecision> = serde_json::from_value(out["result"]["decisions"].clone())?;
    assert_eq!(decisions.len(), 4);
    assert!(
        decisions
            .iter()
            .all(|d| d.status == SubagentStatus::Cancelled),
        "{decisions:#?}"
    );
    Ok(())
}

#[test]
fn read_only_isolation_refuses_mutations_and_leaves_parent_engine_untouched() -> Fallible {
    let live_engine = Engine::demo()?;
    let live_rev = live_engine.revision();
    let live_vias = live_engine.project().vias.len();
    let net = live_engine.project().nets.first().map_or(0, |n| n.id);

    let snapshot_engine = live_engine.fork();
    let library = ChatLibrary::locate()?;
    let grant = library.reach.grant();

    let saw_refusal = Arc::new(AtomicBool::new(false));
    let saw_refusal_c = Arc::clone(&saw_refusal);

    struct MutatingReadOnlyAttempt {
        step: usize,
        net: sparksmith_core::Id,
        rev: u64,
        saw_refusal: Arc<AtomicBool>,
    }

    impl ModelBackend for MutatingReadOnlyAttempt {
        fn label(&self) -> String {
            "attempt-mutate".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.step += 1;
            if self.step == 1 {
                Ok(make_reply(
                    vec![tool_call_part(
                        "m1",
                        "apply",
                        json!({
                            "expected_revision": self.rev,
                            "operations": [{
                                "op": "layout.add_via",
                                "params": {
                                    "via": {
                                        "net": self.net,
                                        "position": [2.0, 2.0],
                                        "drill": 0.3,
                                        "diameter": 0.6,
                                        "span": "through",
                                        "tented": true
                                    }
                                }
                            }]
                        }),
                    )],
                    StopReason::ToolCalls,
                ))
            } else {
                let got_refusal = request.messages.iter().flat_map(|m| &m.content).any(|p| {
                    matches!(p, Part::ToolResult { error: true, text, .. } if text.contains("subagent.read_only"))
                });
                if got_refusal {
                    self.saw_refusal.store(true, Ordering::SeqCst);
                }
                Ok(text_reply(
                    r#"{"summary":"mutation refused as expected","findings":["read_only enforced"]}"#,
                ))
            }
        }
    }

    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(MutatingReadOnlyAttempt {
                step: 0,
                net,
                rev: live_rev,
                saw_refusal: Arc::clone(&saw_refusal_c),
            }))
        }),
        snapshot: Arc::new(move || {
            Ok(SubagentSnapshot {
                engine: snapshot_engine.fork(),
                grant: grant.clone(),
            })
        }),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };

    let out = execute_spawn_agents(
        &json!({
            "tasks": [{
                "id": "ro-check",
                "role": "review",
                "isolation": "read_only",
                "goal": "Attempt unauthorized edit"
            }]
        }),
        &parent_context("parent-ro"),
        &runtime,
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert_eq!(out["ok"], true);
    assert!(
        saw_refusal.load(Ordering::SeqCst),
        "read_only subagent must receive subagent.read_only refusal"
    );
    assert_eq!(live_engine.revision(), live_rev);
    assert_eq!(live_engine.project().vias.len(), live_vias);
    assert!(runtime.candidates.is_empty());
    Ok(())
}

#[test]
fn board_clone_candidates_compute_deterministic_scorecards_and_apply_in_one_undo_step() -> Fallible
{
    let mut live_engine = Engine::demo()?;
    let base_rev = live_engine.revision();
    let base_vias = live_engine.project().vias.len();
    let base_undo_len = live_engine.undo_len();
    let net = live_engine.project().nets.first().map_or(0, |n| n.id);
    let library = ChatLibrary::locate()?;
    let grant = library.reach.grant();

    // Candidate A adds 1 via; Candidate B adds 2 vias. Both run in isolated board_clone sandboxes.
    struct SandboxCandidateModel {
        step: usize,
        net: sparksmith_core::Id,
        base_rev: u64,
    }

    impl ModelBackend for SandboxCandidateModel {
        fn label(&self) -> String {
            "sandbox-candidate".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
            let prompt_text = serde_json::to_string(request.messages).unwrap_or_default();
            let is_cand_b = prompt_text.contains("cand-b");
            self.step += 1;
            if self.step == 1 {
                let mut ops = vec![json!({
                    "op": "layout.add_via",
                    "params": {
                        "via": {
                            "net": self.net,
                            "position": [3.0, 3.0],
                            "drill": 0.3,
                            "diameter": 0.6,
                            "span": "through",
                            "tented": true
                        }
                    }
                })];
                if is_cand_b {
                    ops.push(json!({
                        "op": "layout.add_via",
                        "params": {
                            "via": {
                                "net": self.net,
                                "position": [5.0, 3.0],
                                "drill": 0.3,
                                "diameter": 0.6,
                                "span": "through",
                                "tented": true
                            }
                        }
                    }));
                }
                Ok(make_reply(
                    vec![tool_call_part(
                        "add-vias",
                        "apply",
                        json!({
                            "expected_revision": self.base_rev,
                            "operations": ops
                        }),
                    )],
                    StopReason::ToolCalls,
                ))
            } else if is_cand_b {
                Ok(text_reply(
                    r#"{"summary":"Candidate B added 2 stitching vias","findings":["2 vias added"]}"#,
                ))
            } else {
                Ok(text_reply(
                    r#"{"summary":"Candidate A added 1 compact via","findings":["1 via added"]}"#,
                ))
            }
        }
    }

    let snap_engine = live_engine.fork();
    let snap_grant = grant.clone();
    let candidates = Arc::new(CandidateStore::new());
    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(SandboxCandidateModel {
                step: 0,
                net,
                base_rev,
            }))
        }),
        snapshot: Arc::new(move || {
            Ok(SubagentSnapshot {
                engine: snap_engine.fork(),
                grant: snap_grant.clone(),
            })
        }),
        candidates: Arc::clone(&candidates),
        apply_changeset: None,
    };

    let out = execute_spawn_agents(
        &json!({
            "tasks": [
                {
                    "id": "cand-a",
                    "role": "layout_sandbox",
                    "isolation": "board_clone",
                    "goal": "Add 1 compact via"
                },
                {
                    "id": "cand-b",
                    "role": "layout_sandbox",
                    "isolation": "board_clone",
                    "goal": "Add 2 stitching vias"
                }
            ]
        }),
        &parent_context("parent-sandbox"),
        &runtime,
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert_eq!(out["ok"], true, "{out}");

    // Live parent engine MUST be completely untouched during sandbox execution.
    assert_eq!(live_engine.revision(), base_rev);
    assert_eq!(live_engine.project().vias.len(), base_vias);

    let decisions: Vec<AgentDecision> = serde_json::from_value(out["result"]["decisions"].clone())?;
    assert_eq!(decisions.len(), 2);
    let cand_a = &decisions[0];
    let cand_b = &decisions[1];
    let sc_a = cand_a.scorecard.as_ref().ok_or("missing scorecard A")?;
    let sc_b = cand_b.scorecard.as_ref().ok_or("missing scorecard B")?;
    assert_eq!(sc_a.ops_count, 1);
    assert_eq!(sc_b.ops_count, 2);
    assert_eq!(sc_a.via_count, base_vias as u32 + 1);
    assert_eq!(sc_b.via_count, base_vias as u32 + 2);
    // Candidate A uses 1 fewer via so its deterministic score is strictly higher.
    assert!(sc_a.score > sc_b.score, "sc_a={sc_a:?} sc_b={sc_b:?}");

    // Apply Candidate B (which performed 2 operations!) atomically in 1 undoable step.
    let cid_b = cand_b
        .changeset_id
        .as_deref()
        .ok_or("missing changeset B")?;
    let changeset_b = candidates.get(cid_b).ok_or("changeset B not stored")?;
    let applied = changeset_b.apply_to_engine(&mut live_engine, Some(&grant), None)?;
    assert!(applied.applied);
    assert_eq!(live_engine.project().vias.len(), base_vias + 2);
    assert_eq!(
        live_engine.undo_len(),
        base_undo_len + 1,
        "2-op candidate must commit as exactly 1 undoable step"
    );

    // 1 single undo restores the exact pre-apply board!
    live_engine.undo()?;
    assert_eq!(live_engine.project().vias.len(), base_vias);
    Ok(())
}

#[test]
fn structured_distillation_and_parent_trace_isolation_without_arbitrary_truncation() -> Fallible {
    let library = ChatLibrary::locate()?;
    let long_finding = format!(
        "Detailed engineering analysis: {}",
        "signal-integrity ".repeat(200)
    );
    assert!(
        long_finding.len() > 2400,
        "verify structured decision exceeds old 2400-char threshold without artificial truncation"
    );
    let long_finding_for_subagent = long_finding.clone();

    // Subagent makes a noisy tool call returning a sentinel string, then returns
    // rich structured JSON with summary, findings, and recommendations.
    struct NoisySubagent {
        step: usize,
        long_finding: String,
    }
    impl ModelBackend for NoisySubagent {
        fn label(&self) -> String {
            "noisy-subagent".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, _: &ModelRequest<'_>) -> Result<ModelReply> {
            self.step += 1;
            if self.step == 1 {
                Ok(make_reply(
                    vec![
                        Part::text("RAW_SUBAGENT_THOUGHT_SENTINEL_999"),
                        tool_call_part(
                            "sub-q1",
                            "find",
                            json!({"text": "RAW_SUBAGENT_QUERY_SENTINEL_888"}),
                        ),
                    ],
                    StopReason::ToolCalls,
                ))
            } else {
                let payload = json!({
                    "summary": "Audited power rails and decoupling network.",
                    "findings": [self.long_finding],
                    "recommendations": ["Place 100nF bypass within 1.5mm of U1 VCC pin"]
                });
                Ok(text_reply(&payload.to_string()))
            }
        }
    }

    let runtime = Arc::new(SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(NoisySubagent {
                step: 0,
                long_finding: long_finding_for_subagent.clone(),
            }))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    });

    let config = ChatConfig::new(
        &library,
        ModelProfile::openai_compatible("coordinator-model", 65_536),
        crate::model::Budget::default(),
    )?
    .with_subagents(runtime);

    // Parent coordinator calls `spawn_agents`, then answers the user.
    struct CoordinatorScript {
        replies: VecDeque<ModelReply>,
    }
    impl ModelBackend for CoordinatorScript {
        fn label(&self) -> String {
            "coordinator".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, _: &ModelRequest<'_>) -> Result<ModelReply> {
            Ok(self
                .replies
                .pop_front()
                .unwrap_or_else(|| text_reply("All done.")))
        }
    }
    struct DummyTools;
    impl Tools for DummyTools {
        fn call(&mut self, _: &str, _: &Value) -> Value {
            json!({"ok": true, "result": {}})
        }
    }

    let mut coord = CoordinatorScript {
        replies: VecDeque::from([
            make_reply(
                vec![tool_call_part(
                    "call-spawn",
                    SPAWN_AGENTS_TOOL,
                    json!({
                        "tasks": [{
                            "id": "audit-1",
                            "role": "review",
                            "isolation": "read_only",
                            "goal": "Audit decoupling"
                        }]
                    }),
                )],
                StopReason::ToolCalls,
            ),
            text_reply("Audit complete."),
        ]),
    };

    let mut history = Vec::new();
    let mut events = Vec::new();
    let outcome = chat::turn(
        &config,
        &mut coord,
        &mut history,
        vec![Part::text("Audit the board.")],
        &mut DummyTools,
        &mut |ev| events.push(ev),
        &AtomicBool::new(false),
    );
    assert_eq!(outcome.end, End::Answered);

    // 1. Live lifecycle events emitted in order: Started -> Updated -> Finished.
    let started_pos = events
        .iter()
        .position(|e| matches!(e, Event::SubagentGroupStarted { .. }));
    let updated_pos = events
        .iter()
        .position(|e| matches!(e, Event::SubagentTaskUpdated { .. }));
    let finished_pos = events
        .iter()
        .position(|e| matches!(e, Event::SubagentGroupFinished { .. }));
    assert!(started_pos.is_some() && updated_pos.is_some() && finished_pos.is_some());
    assert!(started_pos < updated_pos && updated_pos < finished_pos);

    // 2. Parent transcript MUST NOT contain raw subagent messages, thoughts, or tool calls.
    let serialized_history = serde_json::to_string(&history)?;
    assert!(
        !serialized_history.contains("RAW_SUBAGENT_THOUGHT_SENTINEL_999"),
        "raw subagent thought leaked into parent history!"
    );
    assert!(
        !serialized_history.contains("RAW_SUBAGENT_QUERY_SENTINEL_888"),
        "raw subagent tool call leaked into parent history!"
    );
    assert!(
        !serialized_history.contains("sub-q1"),
        "raw subagent tool_call_id leaked into parent history!"
    );

    // 3. Structured AgentDecision fields are preserved in full (zero artificial truncation!).
    let finished_decisions = events.iter().find_map(|e| match e {
        Event::SubagentGroupFinished { decisions, .. } => Some(decisions),
        _ => None,
    });
    let decisions = finished_decisions.ok_or("missing finished event")?;
    assert_eq!(decisions.len(), 1);
    assert_eq!(
        decisions[0].summary,
        "Audited power rails and decoupling network."
    );
    assert_eq!(decisions[0].findings, vec![long_finding]);
    assert_eq!(
        decisions[0].recommendations,
        vec!["Place 100nF bypass within 1.5mm of U1 VCC pin"]
    );
    Ok(())
}
