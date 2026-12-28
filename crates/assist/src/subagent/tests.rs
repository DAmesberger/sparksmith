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
        online: None,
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
        budget: crate::model::Budget::default(),
        spent_requests: 0,
        spent_usage: crate::usage::Usage::default(),
        started: None,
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
                online: None,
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
                                        "tenting": "both"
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
                online: None,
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
                            "tenting": "both"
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
                                "tenting": "both"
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
                online: None,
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

#[test]
fn workflow_runner_exposes_subagents_runs_parallel_fanout_applies_candidate_and_dedupes_inspect()
-> Fallible {
    use crate::desk::{Called, Desk, Work};
    use crate::profile::AssistLibrary;
    use crate::run::RunConfig;
    use crate::turn_metrics::TurnMetricsCollector;
    use crate::workflow::control::{ControlAnswer, ControlCard};
    use crate::workflow::event::{RunEnd, WorkflowEvent};
    use crate::workflow::runner::{Person, WorkflowRun, run_workflow};
    use crate::workflow::{Loaded, Source, Workflow};
    use sparksmith_io::shipped::ShippedLibrary;

    let wf_json = json!({
        "format": 1,
        "id": "subagent-wf-test",
        "version": "1.0",
        "title": "Subagent workflow test",
        "summary": "Verify native parallel subagents in workflow::runner.",
        "intents": ["test subagents", "fan out specialists", "apply winning candidate"],
        "needs": [
            {"module": "project", "major": 6, "minor": 0},
            {"module": "layout", "major": 7, "minor": 0},
            {"module": "assist", "major": 1, "minor": 0}
        ],
        "reach": {
            "project": "edit",
            "layout": "edit",
            "assist": "edit"
        },
        "inputs": {},
        "outputs": {
            "done": {
                "help": "Step summary",
                "fields": {
                    "summary": {"type": "text", "help": "One line summary"}
                }
            }
        },
        "steps": [
            {
                "id": "work",
                "kind": "model",
                "title": "Do work",
                "goal": "Fan out subagents and apply winning candidate.",
                "method": "method.md#work",
                "output": "done"
            },
            {
                "id": "finish",
                "kind": "result",
                "title": "Done",
                "items": [{"title": "Summary", "from": "/steps/work/summary"}]
            }
        ]
    });
    let workflow = Workflow::parse(&wf_json.to_string(), "subagent-wf-test/workflow.json")
        .map_err(|e| format!("parse workflow: {e}"))?;
    let loaded = Loaded {
        workflow,
        method: "## Work\n\nUse spawn_agents and apply_candidate.\n".into(),
        digest: "sha256:test000000000000".into(),
        source: Source::Shipped,
        folder: std::path::PathBuf::new(),
        own_harnesses: None,
        replaces: None,
    };

    struct SharedDesk(Arc<Mutex<Session>>);
    impl Desk for SharedDesk {
        fn verb(&mut self, grant: &Grant, turn: Option<&str>, verb: &str, input: Value) -> Called {
            match self.0.lock() {
                Ok(mut guard) => guard.verb(grant, turn, verb, input),
                Err(_) => Called::refused(crate::verbs::failure(
                    "lock.poisoned",
                    "test session lock poisoned".into(),
                )),
            }
        }
        fn call(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
            match self.0.lock() {
                Ok(mut guard) => guard.call(grant, turn, entry, params),
                Err(_) => {
                    crate::verbs::failure("lock.poisoned", "test session lock poisoned".into())
                }
            }
        }
        fn session(&mut self, work: Work) {
            if let Ok(mut guard) = self.0.lock() {
                work(&mut guard);
            }
        }
    }

    let shared_session = Arc::new(Mutex::new(Session::fixture(Engine::demo()?)));
    let (start_rev, start_vias, demo_net) = {
        let guard = shared_session.lock().map_err(|_| "session lock poisoned")?;
        let proj = guard.engine().project();
        (
            guard.engine().revision(),
            proj.vias.len(),
            proj.nets.first().map(|n| n.id).ok_or("no demo net")?,
        )
    };
    let grant = default_sandbox_grant();

    // Subagent backend: asserts MAX_DEPTH = 1 (never receives spawn_agents or apply_candidate).
    // If isolation is board_clone (tools include `apply`), adds a via; otherwise summarizes.
    struct MockSubagent {
        turn: u32,
        rev: u64,
        net: u64,
        saw_forbidden_tool: Arc<AtomicBool>,
    }
    impl ModelBackend for MockSubagent {
        fn label(&self) -> String {
            "wf-mock-subagent".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.turn += 1;
            if request
                .tools
                .iter()
                .any(|t| t.name == SPAWN_AGENTS_TOOL || t.name == APPLY_CANDIDATE_TOOL)
            {
                self.saw_forbidden_tool.store(true, Ordering::SeqCst);
            }
            let can_edit = request.tools.iter().any(|t| t.name == "apply");
            if can_edit && self.turn == 1 {
                Ok(make_reply(
                    vec![tool_call_part(
                        "sandbox-via",
                        "apply",
                        json!({
                            "expected_revision": self.rev,
                            "operations": [{
                                "op": "layout.add_via",
                                "params": {
                                    "via": {
                                        "net": self.net,
                                        "position": [2.5, 2.5],
                                        "drill": 0.3,
                                        "diameter": 0.6,
                                        "span": "through",
                                        "tenting": "both"
                                    }
                                }
                            }]
                        }),
                    )],
                    StopReason::ToolCalls,
                ))
            } else {
                let msg = if can_edit {
                    json!({
                        "summary": "Added stitching via in sandbox candidate.",
                        "findings": ["Sandbox edit succeeded cleanly."],
                        "recommendations": ["Apply this candidate."]
                    })
                } else {
                    json!({
                        "summary": "Inspected board components in read-only mode.",
                        "findings": ["Found demo parts."],
                        "recommendations": ["Proceed with layout."]
                    })
                };
                Ok(text_reply(&msg.to_string()))
            }
        }
    }

    let saw_forbidden_tool = Arc::new(AtomicBool::new(false));
    let saw_forbidden_cb = Arc::clone(&saw_forbidden_tool);
    let snap_session = Arc::clone(&shared_session);
    let snap_grant = grant.clone();
    let runtime = Arc::new(SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(MockSubagent {
                turn: 0,
                rev: start_rev,
                net: demo_net,
                saw_forbidden_tool: Arc::clone(&saw_forbidden_cb),
            }))
        }),
        snapshot: Arc::new(move || {
            let guard = snap_session
                .lock()
                .map_err(|_| Error::Config("session lock poisoned".into()))?;
            Ok(SubagentSnapshot {
                engine: guard.engine().fork(),
                grant: snap_grant.clone(),
                online: None,
            })
        }),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    });

    // Coordinator backend drives:
    // 1. project.inspect {}
    // 2. redundant project.inspect {} -> expects cached: true
    // 3. spawn_agents (1 read_only + 1 board_clone)
    // 4. apply_candidate with returned changeset_id
    // 5. project.inspect {} -> expects fresh (not cached) at incremented revision
    // 6. assist.step_result
    struct WorkflowCoord {
        step: u32,
        saw_subagent_tools: bool,
        saw_cached_inspect: bool,
        saw_fresh_inspect_after_apply: bool,
    }
    impl ModelBackend for WorkflowCoord {
        fn label(&self) -> String {
            "wf-coordinator".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.step += 1;
            let has_spawn = request.tools.iter().any(|t| t.name == SPAWN_AGENTS_TOOL);
            let has_apply = request.tools.iter().any(|t| t.name == APPLY_CANDIDATE_TOOL);
            self.saw_subagent_tools = has_spawn && has_apply;

            let last_tool_result = || -> Option<Value> {
                request
                    .messages
                    .last()?
                    .content
                    .iter()
                    .find_map(|p| match p {
                        Part::ToolResult { text, .. } => serde_json::from_str(text).ok(),
                        _ => None,
                    })
            };

            match self.step {
                1 => Ok(make_reply(
                    vec![tool_call_part(
                        "wf-i1",
                        "query",
                        json!({"name": "project.inspect", "params": {}}),
                    )],
                    StopReason::ToolCalls,
                )),
                2 => Ok(make_reply(
                    vec![tool_call_part(
                        "wf-i2",
                        "query",
                        json!({"name": "project.inspect"}),
                    )],
                    StopReason::ToolCalls,
                )),
                3 => {
                    if let Some(prev) = last_tool_result()
                        && prev["cached"] == true
                    {
                        self.saw_cached_inspect = true;
                    }
                    Ok(make_reply(
                        vec![tool_call_part(
                            "wf-spawn",
                            SPAWN_AGENTS_TOOL,
                            json!({
                                "tasks": [
                                    {
                                        "id": "res-1",
                                        "role": "research",
                                        "isolation": "read_only",
                                        "goal": "List demo parts"
                                    },
                                    {
                                        "id": "sb-1",
                                        "role": "layout_sandbox",
                                        "isolation": "board_clone",
                                        "goal": "Rename board in sandbox"
                                    }
                                ]
                            }),
                        )],
                        StopReason::ToolCalls,
                    ))
                }
                4 => {
                    let prev = last_tool_result()
                        .ok_or_else(|| Error::Protocol("missing spawn_agents result".into()))?;
                    let cid = prev["decisions"]
                        .as_array()
                        .and_then(|arr| {
                            arr.iter()
                                .find_map(|d| d["changeset_id"].as_str().map(str::to_owned))
                        })
                        .ok_or_else(|| {
                            Error::Protocol(format!("missing changeset_id in {prev}"))
                        })?;
                    Ok(make_reply(
                        vec![tool_call_part(
                            "wf-apply",
                            APPLY_CANDIDATE_TOOL,
                            json!({"changeset_id": cid}),
                        )],
                        StopReason::ToolCalls,
                    ))
                }
                5 => Ok(make_reply(
                    vec![tool_call_part(
                        "wf-i3",
                        "query",
                        json!({"name": "project.inspect", "params": {}}),
                    )],
                    StopReason::ToolCalls,
                )),
                _ => {
                    if let Some(prev) = last_tool_result()
                        && prev.get("cached").is_none()
                    {
                        self.saw_fresh_inspect_after_apply = true;
                    }
                    Ok(make_reply(
                        vec![tool_call_part(
                            "wf-done",
                            "query",
                            json!({
                                "name": "assist.step_result",
                                "params": {
                                    "step": "work",
                                    "result": {"summary": "Subagents ran and winner applied."}
                                }
                            }),
                        )],
                        StopReason::ToolCalls,
                    ))
                }
            }
        }
    }

    struct TestPerson {
        model_events: Vec<Event>,
        collector: TurnMetricsCollector,
    }
    impl Person for TestPerson {
        fn event(&mut self, _: &WorkflowEvent) {}
        fn model_event(&mut self, event: &Event) {
            match event {
                Event::SubagentGroupFinished { decisions, .. } => {
                    self.collector.record_subagent_group_finished(decisions);
                }
                Event::Call {
                    name,
                    state: crate::CallState::Done { reply, .. },
                    ..
                } if name == APPLY_CANDIDATE_TOOL
                    && serde_json::from_str::<Value>(reply)
                        .ok()
                        .and_then(|v| v.get("applied").and_then(Value::as_bool))
                        .unwrap_or(false) =>
                {
                    self.collector.record_sandbox_winner_applied();
                }
                _ => {}
            }
            self.model_events.push(event.clone());
        }
        fn answer(&mut self, _: &str, _: &[ControlCard]) -> Option<ControlAnswer> {
            None
        }
    }

    let shipped = ShippedLibrary::locate()?;
    let assist_lib = AssistLibrary::load(&shipped)?;
    let cfg = RunConfig::new(
        &assist_lib,
        ModelProfile::openai_compatible("coordinator-model", 65_536),
        None,
        None,
    )?
    .with_subagents(runtime);

    let mut coord = WorkflowCoord {
        step: 0,
        saw_subagent_tools: false,
        saw_cached_inspect: false,
        saw_fresh_inspect_after_apply: false,
    };
    let mut desk = SharedDesk(Arc::clone(&shared_session));
    let mut person = TestPerson {
        model_events: Vec::new(),
        collector: TurnMetricsCollector::new(Some("run-wf-subagent".into()), 1),
    };
    let cancel = AtomicBool::new(false);

    let outcome = run_workflow(
        WorkflowRun {
            loaded: &loaded,
            inputs: serde_json::Map::new(),
            grant,
            config: &cfg,
            start_step: None,
        },
        &mut coord,
        &mut desk,
        &mut person,
        &cancel,
    )?;

    assert_eq!(outcome.end, RunEnd::Done);
    assert!(
        coord.saw_subagent_tools,
        "workflow model step must expose spawn_agents and apply_candidate"
    );
    assert!(
        !saw_forbidden_tool.load(Ordering::SeqCst),
        "subagent must never receive spawn_agents or apply_candidate (MAX_DEPTH = 1)"
    );
    assert!(
        coord.saw_cached_inspect,
        "identical project.inspect at same revision in workflow must return cached: true"
    );
    assert!(
        coord.saw_fresh_inspect_after_apply,
        "project.inspect after apply_candidate mutation must execute fresh"
    );

    let started_pos = person
        .model_events
        .iter()
        .position(|e| matches!(e, Event::SubagentGroupStarted { .. }));
    let updated_pos = person
        .model_events
        .iter()
        .position(|e| matches!(e, Event::SubagentTaskUpdated { .. }));
    let finished_pos = person
        .model_events
        .iter()
        .position(|e| matches!(e, Event::SubagentGroupFinished { .. }));
    assert!(started_pos.is_some() && updated_pos.is_some() && finished_pos.is_some());
    assert!(started_pos < updated_pos && updated_pos < finished_pos);

    let metrics = person.collector.finish(Some("converged".into()));
    assert_eq!(metrics.subagent_count, Some(2));
    assert!(metrics.subagent_decision_chars.unwrap_or(0) > 0);
    assert_eq!(metrics.sandbox_winner_applied, Some(true));

    let guard = shared_session.lock().map_err(|_| "session lock poisoned")?;
    assert_eq!(guard.engine().project().vias.len(), start_vias + 1);
    assert!(guard.engine().revision() > start_rev);
    Ok(())
}

#[test]
fn subagent_enforces_compact_surface_inspect_dedupe_reply_limit_thinking_budget_and_grace_turn()
-> Fallible {
    struct GuardrailBackend {
        turn: usize,
        saw_compact_describe: Arc<AtomicBool>,
        saw_deduped_inspect: Arc<AtomicBool>,
        saw_script_read_only_refusal: Arc<AtomicBool>,
        saw_grace_turn_no_tools: Arc<AtomicBool>,
        saw_capped_output: Arc<AtomicBool>,
        max_reply_len: Arc<AtomicUsize>,
    }

    impl ModelBackend for GuardrailBackend {
        fn label(&self) -> String {
            "guardrail-subagent".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }
        fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.turn += 1;
            if request.max_output_tokens
                <= crate::model::profile::DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS
                && request.reasoning == Some(crate::model::reasoning::Reasoning::Low)
            {
                self.saw_capped_output.store(true, Ordering::SeqCst);
            }
            for msg in request.messages {
                for part in &msg.content {
                    if let Part::ToolResult {
                        text,
                        call_id,
                        error,
                        ..
                    } = part
                    {
                        self.max_reply_len.fetch_max(text.len(), Ordering::SeqCst);
                        if call_id == "desc_full" && !*error && text.len() < 20_000 {
                            self.saw_compact_describe.store(true, Ordering::SeqCst);
                        }
                        if call_id == "insp_2"
                            && let Ok(v) = serde_json::from_str::<Value>(text)
                            && v["cached"] == true
                        {
                            self.saw_deduped_inspect.store(true, Ordering::SeqCst);
                        }
                        if call_id == "bad_script" && *error && text.contains("subagent.read_only")
                        {
                            self.saw_script_read_only_refusal
                                .store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
            if request.tools.is_empty() {
                self.saw_grace_turn_no_tools.store(true, Ordering::SeqCst);
                return Ok(text_reply(
                    r#"{"summary":"grace summary","findings":["compact describe","inspect deduped"],"recommendations":["use presets"]}"#,
                ));
            }
            match self.turn {
                1 => Ok(make_reply(
                    vec![
                        tool_call_part(
                            "desc_full",
                            "describe",
                            json!({"name": "library.generate_part", "detail": "full"}),
                        ),
                        tool_call_part(
                            "insp_1",
                            "query",
                            json!({"name": "project.inspect", "params": {"at": "/project/instances"}}),
                        ),
                        tool_call_part(
                            "bad_script",
                            "script",
                            json!({"code": "return 1;", "read_only": false}),
                        ),
                    ],
                    StopReason::ToolCalls,
                )),
                _ => Ok(make_reply(
                    vec![tool_call_part(
                        "insp_2",
                        "query",
                        json!({"name": "project.inspect", "params": {"at": "/project/instances"}}),
                    )],
                    StopReason::ToolCalls,
                )),
            }
        }
    }

    let saw_compact_describe = Arc::new(AtomicBool::new(false));
    let saw_deduped_inspect = Arc::new(AtomicBool::new(false));
    let saw_script_read_only_refusal = Arc::new(AtomicBool::new(false));
    let saw_grace_turn_no_tools = Arc::new(AtomicBool::new(false));
    let saw_capped_output = Arc::new(AtomicBool::new(false));
    let max_reply_len = Arc::new(AtomicUsize::new(0));

    let c1 = Arc::clone(&saw_compact_describe);
    let c2 = Arc::clone(&saw_deduped_inspect);
    let c3 = Arc::clone(&saw_script_read_only_refusal);
    let c4 = Arc::clone(&saw_grace_turn_no_tools);
    let c5 = Arc::clone(&saw_capped_output);
    let c6 = Arc::clone(&max_reply_len);

    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(GuardrailBackend {
                turn: 0,
                saw_compact_describe: Arc::clone(&c1),
                saw_deduped_inspect: Arc::clone(&c2),
                saw_script_read_only_refusal: Arc::clone(&c3),
                saw_grace_turn_no_tools: Arc::clone(&c4),
                saw_capped_output: Arc::clone(&c5),
                max_reply_len: Arc::clone(&c6),
            }))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };

    let mut parent = parent_context("parent-guardrails");
    parent.profile = ModelProfile::openai_compatible("qwen-local", 65_536);
    parent.ai_mode = Some(AiPrivacyMode::EuSovereign);
    parent.max_turns_override = Some(2);

    let out = execute_spawn_agents(
        &json!({
            "tasks": [{
                "id": "audit-1",
                "role": "review",
                "isolation": "read_only",
                "goal": "Audit schematic and PCB"
            }]
        }),
        &parent,
        &runtime,
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert_eq!(out["ok"], true, "{out}");
    let decisions: Vec<AgentDecision> = serde_json::from_value(out["result"]["decisions"].clone())?;
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].turns_used, 2);
    assert_eq!(decisions[0].summary, "grace summary");
    assert_eq!(
        decisions[0].findings,
        vec!["compact describe", "inspect deduped"]
    );
    assert_eq!(decisions[0].recommendations, vec!["use presets"]);
    assert!(saw_compact_describe.load(Ordering::SeqCst));
    assert!(saw_deduped_inspect.load(Ordering::SeqCst));
    assert!(saw_script_read_only_refusal.load(Ordering::SeqCst));
    assert!(saw_grace_turn_no_tools.load(Ordering::SeqCst));
    assert!(saw_capped_output.load(Ordering::SeqCst));
    assert!(max_reply_len.load(Ordering::SeqCst) <= SUBAGENT_REPLY_LIMIT_CHARS);
    // Ensure script is exposed in both isolation modes while spawn_agents/apply_candidate stay absent.
    let ro_names: Vec<String> = subagent_tools_for(Isolation::ReadOnly)
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(ro_names.contains(&crate::verbs::SCRIPT.to_owned()));
    assert!(!ro_names.contains(&SPAWN_AGENTS_TOOL.to_owned()));
    assert!(!ro_names.contains(&APPLY_CANDIDATE_TOOL.to_owned()));
    Ok(())
}

#[test]
fn scorecard_penalizes_unplaced_parts_and_tracks_placement_health() -> Fallible {
    let clean_engine = Engine::demo()?;
    let check_settings = *clean_engine.check_settings();
    let clean_score = compute_scorecard(clean_engine.project(), &check_settings, 0);

    // Clone the project and remove all placements to simulate an unplaced board.
    let mut unplaced_project = clean_engine.project().clone();
    let expected_unplaced = unplaced_project.instances.len();
    assert!(expected_unplaced > 0, "demo project must have instances");
    unplaced_project.placements = sparksmith_core::Shared::new(Vec::new());
    let unplaced_score = compute_scorecard(&unplaced_project, &check_settings, 0);

    assert!(
        unplaced_score.unplaced_parts >= u32::try_from(expected_unplaced).unwrap_or(1),
        "expected unplaced_parts >= {expected_unplaced}, got {:?}",
        unplaced_score
    );
    assert!(
        unplaced_score.score < clean_score.score,
        "unplaced board score ({}) must be strictly lower than placed demo score ({})",
        unplaced_score.score,
        clean_score.score
    );
    Ok(())
}

#[test]
fn build_board_method_has_zero_scope_project_bug_and_documents_subagents() -> Fallible {
    let shipped = sparksmith_io::shipped::ShippedLibrary::locate()?;
    let bytes = shipped.read(
        sparksmith_io::shipped::Shelf::Assist,
        "workflows/build-board/method.md",
        256 * 1024,
    )?;
    let text = String::from_utf8(bytes)?;
    assert!(
        !text.contains(r#""scope":"project""#) && !text.contains(r#""scope": "project""#),
        "build-board/method.md must never instruct invalid scope:\"project\""
    );
    assert!(text.contains(r#""scope":"component""#));
    assert!(text.contains("wire-to-board"));
    assert!(text.contains("spawn_agents"));
    assert!(text.contains("apply_candidate"));
    Ok(())
}

#[test]
fn subagent_fan_out_enforces_parent_max_requests_and_accounts_usage() -> Fallible {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    struct CountingBackend {
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for CountingBackend {
        fn label(&self) -> String {
            "counting".into()
        }

        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }

        fn send(&mut self, _request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ModelReply {
                model: "counting".into(),
                content: vec![tool_call_part(
                    "c1",
                    "query",
                    json!({"name": "project.inspect", "params": {"at": "/project/name"}}),
                )],
                stop: StopReason::ToolCalls,
                usage: Usage {
                    input_tokens: 120,
                    output_tokens: 30,
                    ..Usage::default()
                },
                usage_estimated: false,
                relay_meta: None,
            })
        }
    }

    let runtime = SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(CountingBackend {
                calls: Arc::clone(&calls_ref),
            }))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    };

    let mut parent = parent_context("budget-req-test");
    parent.max_turns_override = Some(5);
    parent.budget = crate::model::Budget {
        max_requests: Some(3),
        ..crate::model::Budget::default()
    };
    parent.spent_requests = 1; // Only 2 requests remain for the entire fan-out!

    let out = execute_spawn_agents_accounted(
        &json!({
            "tasks": [
                {"id": "t1", "role": "research", "isolation": "read_only", "goal": "Inspect 1"},
                {"id": "t2", "role": "review", "isolation": "read_only", "goal": "Inspect 2"},
                {"id": "t3", "role": "summarize", "isolation": "read_only", "goal": "Inspect 3"},
                {"id": "t4", "role": "research", "isolation": "read_only", "goal": "Inspect 4"}
            ]
        }),
        &parent,
        &runtime,
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert_eq!(out.envelope["ok"], true, "{}", out.envelope);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "concurrent subagents must never exceed remaining parent max_requests"
    );
    assert_eq!(out.requests, 2);
    assert_eq!(out.usage.input_tokens, 240);
    assert_eq!(out.usage.output_tokens, 60);
    let decision_requests: u32 = out.decisions.iter().map(|d| d.requests_used).sum();
    assert_eq!(decision_requests, 2);
    assert!(
        out.decisions
            .iter()
            .any(|d| d.status == SubagentStatus::Failed && d.summary.contains("budget")),
        "tasks stopped by parent request budget must report budget failure: {:?}",
        out.decisions
    );
    Ok(())
}

#[test]
fn chat_turn_folds_subagent_usage_into_parent_tally_and_enforces_total_token_budget() -> Fallible {
    let library = ChatLibrary::locate()?;
    let subagent_calls = Arc::new(AtomicUsize::new(0));
    let subagent_calls_ref = Arc::clone(&subagent_calls);

    struct HeavyTokenSubagent {
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for HeavyTokenSubagent {
        fn label(&self) -> String {
            "heavy-subagent".into()
        }

        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(None)
        }

        fn send(&mut self, _request: &ModelRequest<'_>) -> Result<ModelReply> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ModelReply {
                model: "heavy-subagent".into(),
                content: vec![Part::text(r#"{"summary":"done","findings":["ok"]}"#)],
                stop: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 10_000,
                    output_tokens: 4_000,
                    ..Usage::default()
                },
                usage_estimated: false,
                relay_meta: None,
            })
        }
    }

    struct ParentBackend {
        replies: VecDeque<ModelReply>,
    }

    impl ModelBackend for ParentBackend {
        fn label(&self) -> String {
            "parent".into()
        }

        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(Some(1_000))
        }

        fn send(&mut self, _request: &ModelRequest<'_>) -> Result<ModelReply> {
            Ok(self
                .replies
                .pop_front()
                .unwrap_or_else(|| text_reply("Should not run after budget exhausted.")))
        }
    }

    struct NoopTools;
    impl Tools for NoopTools {
        fn call(&mut self, _name: &str, _input: &Value) -> Value {
            json!({"ok": false, "error": {"code": "unused", "message": "unused"}})
        }
    }

    let runtime = Arc::new(SubagentRuntime {
        connect: Arc::new(move || {
            Ok(Box::new(HeavyTokenSubagent {
                calls: Arc::clone(&subagent_calls_ref),
            }))
        }),
        snapshot: Arc::new(demo_snapshot),
        candidates: Arc::new(CandidateStore::new()),
        apply_changeset: None,
    });

    let mut parent_backend = ParentBackend {
        replies: VecDeque::from(vec![
            ModelReply {
                model: "parent".into(),
                content: vec![tool_call_part(
                    "call-spawn",
                    SPAWN_AGENTS_TOOL,
                    json!({
                        "tasks": [
                            {"id": "s1", "role": "research", "isolation": "read_only", "goal": "First"},
                            {"id": "s2", "role": "review", "isolation": "read_only", "goal": "Second"}
                        ]
                    }),
                )],
                stop: StopReason::ToolCalls,
                usage: Usage {
                    input_tokens: 2_000,
                    output_tokens: 100,
                    ..Usage::default()
                },
                usage_estimated: false,
                relay_meta: None,
            },
            text_reply("Final answer that should be blocked by parent token budget."),
        ]),
    };

    let config = ChatConfig::new(
        &library,
        ModelProfile::openai_compatible("coordinator-model", 16_384),
        crate::model::Budget {
            max_total_tokens: Some(15_000),
            ..crate::model::Budget::default()
        },
    )?
    .with_subagents(runtime);

    let mut history = Vec::new();
    let mut tools = NoopTools;
    let cancel = AtomicBool::new(false);
    let outcome = chat::turn(
        &config,
        &mut parent_backend,
        &mut history,
        vec![Part::text("Run subagents")],
        &mut tools,
        &mut |_| {},
        &cancel,
    );

    assert!(
        subagent_calls.load(Ordering::SeqCst) >= 1,
        "at least one subagent should have run"
    );
    assert!(
        outcome.usage.requests >= 2,
        "parent outcome requests ({}) must include subagent requests",
        outcome.usage.requests
    );
    assert!(
        outcome.usage.reported.input_tokens >= 12_000
            && outcome.usage.reported.output_tokens >= 4_100,
        "parent tally must include subagent token usage: {:?}",
        outcome.usage.reported
    );
    assert!(
        matches!(
            outcome.end,
            End::Limit {
                hit: crate::chat::Hit::Tokens,
                ..
            }
        ),
        "parent turn must stop on token budget after subagent usage, got {:?}",
        outcome.end
    );
    Ok(())
}

fn collect_markdown_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> Fallible {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_markdown_files(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Extract `(preceding_word, domain.verb)` pairs from prompt text and return
/// any unknown catalog command or wrong MCP verb (`query`/`apply`/`act`/`show`).
fn check_prompt_catalog_references(
    source_label: &str,
    text: &str,
    known_domains: &std::collections::BTreeSet<&'static str>,
) -> Vec<String> {
    use sparksmith_automation::mcp::catalog;
    use sparksmith_automation::session::metadata::Kind;
    use sparksmith_core::diagnostics::FindingCode;
    use std::str::FromStr;

    const FILE_EXTENSIONS: &[&str] = &["sparksmith", "json", "md", "wasm", "pdf", "svg", "txt"];
    let bytes = text.as_bytes();
    let is_ident = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    let mut errors = Vec::new();

    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_lowercase() && (i == 0 || !is_ident(bytes[i - 1])) {
            let start = i;
            while i < bytes.len() && is_ident(bytes[i]) {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_lowercase() {
                let dot = i;
                i += 1;
                while i < bytes.len() && is_ident(bytes[i]) {
                    i += 1;
                }
                let end = i;
                // Skip dotted chains like `a.b.c` or identifiers followed by `.` or uppercase.
                let followed_by_dot = end < bytes.len() && bytes[end] == b'.';
                let preceded_by_dot = start > 0 && bytes[start - 1] == b'.';
                if followed_by_dot || preceded_by_dot {
                    continue;
                }
                let domain = &text[start..dot];
                let verb = &text[dot + 1..end];
                let full = &text[start..end];
                if !known_domains.contains(domain) || FILE_EXTENSIONS.contains(&verb) {
                    continue;
                }
                if FindingCode::from_str(full).is_ok() {
                    continue;
                }
                if catalog::entry(full).is_none() {
                    errors.push(format!("{source_label}: unknown catalog command `{full}`"));
                    continue;
                }
                // Check explicit preceding MCP verb (`query`, `apply`, `act`, `show`)
                // or JSON `"op": "<full>"`.
                let prefix = text[..start].trim_end_matches([' ', '\t', '`']);
                let verb_word = prefix
                    .rsplit(|c: char| !c.is_ascii_alphabetic())
                    .next()
                    .unwrap_or("");
                let expected_kind = if prefix.ends_with("\"op\":")
                    || prefix.ends_with("\"op\": ")
                    || prefix.ends_with("\"op\":\"")
                    || prefix.ends_with("\"op\": \"")
                {
                    Some(("op", Kind::Operation))
                } else {
                    match verb_word {
                        "query" => Some(("query", Kind::Query)),
                        "apply" => Some(("apply", Kind::Operation)),
                        "act" => Some(("act", Kind::Action)),
                        "show" => Some(("show", Kind::Show)),
                        _ => None,
                    }
                };
                if let Some((used_verb, kind)) = expected_kind
                    && let Err(why) = catalog::resolve(kind, full)
                {
                    errors.push(format!(
                        "{source_label}: `{used_verb} {full}` mismatches catalog kind ({why:?})"
                    ));
                }
            }
        } else {
            i += 1;
        }
    }
    errors
}

#[test]
fn shipped_prompts_and_subagent_guidance_resolve_against_live_catalog() -> Fallible {
    use sparksmith_automation::mcp::catalog;

    let known_domains: std::collections::BTreeSet<&'static str> = catalog::reachable()
        .filter_map(|e| e.name.split_once('.').map(|(d, _)| d))
        .collect();

    // Negative self-check: prove the gate catches the exact AUT-09 drift patterns.
    let drift_sample =
        "Use `act library.place_from_folder` or `rules.edit` or `schematic.place_symbol`.";
    let drift_hits =
        check_prompt_catalog_references("negative-check", drift_sample, &known_domains);
    assert!(
        drift_hits
            .iter()
            .any(|e| e.contains("act library.place_from_folder")),
        "gate must catch wrong MCP verb: {drift_hits:?}"
    );
    assert!(
        drift_hits.iter().any(|e| e.contains("rules.edit")),
        "gate must catch non-existent rules.edit: {drift_hits:?}"
    );
    assert!(
        drift_hits
            .iter()
            .any(|e| e.contains("schematic.place_symbol")),
        "gate must catch non-existent schematic.place_symbol: {drift_hits:?}"
    );

    let mut errors = Vec::new();

    // Check every shipped markdown prompt under `library/assist/`.
    let shipped = sparksmith_io::shipped::ShippedLibrary::locate()?;
    let assist_dir = shipped.shelf(sparksmith_io::shipped::Shelf::Assist);
    let mut md_files = Vec::new();
    collect_markdown_files(&assist_dir, &mut md_files)?;
    assert!(
        !md_files.is_empty(),
        "expected shipped markdown files in {}",
        assist_dir.display()
    );
    for path in md_files {
        let text = std::fs::read_to_string(&path)?;
        let label = path
            .strip_prefix(&assist_dir)
            .unwrap_or(&path)
            .display()
            .to_string();
        errors.extend(check_prompt_catalog_references(
            &label,
            &text,
            &known_domains,
        ));
    }

    // Check shipped Rust subagent system & per-role user prompt strings.
    errors.extend(check_prompt_catalog_references(
        "subagent::SUBAGENT_SHARED_SYSTEM_PROMPT",
        subagent_system_prompt(),
        &known_domains,
    ));
    for role in [
        AgentRole::Research,
        AgentRole::PartAuthor,
        AgentRole::Review,
        AgentRole::LayoutSandbox,
        AgentRole::Summarize,
        AgentRole::Coordinator,
        AgentRole::QuickAsk,
    ] {
        let spec = SubagentTaskSpec {
            id: "check".into(),
            role,
            isolation: Isolation::ReadOnly,
            goal: "verify prompt".into(),
            context_refs: Vec::new(),
        };
        let prompt = subagent_user_prompt(&spec);
        errors.extend(check_prompt_catalog_references(
            &format!("subagent_user_prompt({role:?})"),
            &prompt,
            &known_domains,
        ));
    }

    assert!(
        errors.is_empty(),
        "shipped prompt catalog drift detected:\n{}",
        errors.join("\n")
    );
    Ok(())
}
