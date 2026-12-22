//! Shortening, clearing and condensing on recorded conversation shapes.
use super::*;
use crate::model::{ModelBackend, ModelReply, StopReason};
use crate::usage::Usage;
use serde_json::json;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![Part::text(text)],
    }
}

fn calls(calls: &[(&str, &str, Value)]) -> Message {
    Message {
        role: Role::Assistant,
        content: calls
            .iter()
            .map(|(id, verb, input)| Part::ToolCall {
                id: (*id).into(),
                name: (*verb).into(),
                input: input.clone(),
                malformed: None,
                replay: None,
            })
            .collect(),
    }
}

fn results(replies: &[(&str, String)]) -> Message {
    Message {
        role: Role::User,
        content: replies
            .iter()
            .map(|(id, text)| Part::ToolResult {
                call_id: (*id).into(),
                text: text.clone(),
                error: false,
                images: Vec::new(),
            })
            .collect(),
    }
}

fn answer(text: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![Part::text(text)],
    }
}

/// A bulky listing, as `library.search` or `project.inspect` give.
fn bulky(n: usize) -> String {
    let items: Vec<Value> = (0..n)
        .map(|i| json!({"id": i, "name": format!("Part {i}"), "description": "x".repeat(80)}))
        .collect();
    json!({"results": items}).to_string()
}

fn texts(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|p| match p {
            Part::ToolResult { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_long_reply_is_shortened_as_json_and_says_how_to_ask_for_less() {
    let value: Value = serde_json::from_str(&bulky(400)).unwrap_or_default();
    let text = shrink(&value, 4_000);
    assert!(text.len() <= 4_000, "{}", text.len());
    let read: Value = serde_json::from_str(&text).unwrap_or_default();
    assert!(
        read["_shortened"]
            .as_str()
            .is_some_and(|n| n.contains("narrower")),
        "{text}"
    );
    // The first items stay whole; the rest are counted.
    assert_eq!(read["results"][0]["name"], "Part 0");
    assert!(text.contains("more"), "{text}");
    // A reply that fits is as it was.
    assert_eq!(shrink(&json!({"ok": 1}), 4_000), r#"{"ok":1}"#);
}

#[test]
fn shortening_obeys_small_byte_budgets_for_ordinary_replies() {
    let reply = json!("🔌".repeat(1_000));
    for budget in 0..=250 {
        let short = shrink(&reply, budget);
        assert!(short.len() <= budget, "{budget}: {short}");
        assert_eq!(short.is_empty(), budget == 0);
    }
}

#[test]
fn bulky_replies_read_and_moved_past_are_cleared_together_and_name_their_call() -> Fallible {
    let policy = Policy {
        batch_chars: 20_000,
        ..crate::chat::tests::config()?.policy
    };
    let search = json!({"name": "library.search", "params": {"query": "resistor"}});
    let mut history = vec![
        user("Build it."),
        calls(&[("a", "query", search.clone())]),
        results(&[("a", bulky(120))]),
        calls(&[("b", "query", json!({"name": "project.issues"}))]),
        results(&[("b", "{\"open\":0}".into())]),
        calls(&[("c", "query", search)]),
        results(&[("c", bulky(120))]),
    ];
    // One bulky reply behind the kept rounds is not yet enough.
    assert_eq!(clear_settled(&mut history, &policy), 0);
    history.push(calls(&[("d", "query", json!({"name": "project.issues"}))]));
    history.push(results(&[("d", "{\"open\":0}".into())]));
    history.push(calls(&[("e", "query", json!({"name": "project.issues"}))]));
    history.push(results(&[("e", "{\"open\":0}".into())]));
    // Two are: both go at once; small replies and the kept rounds stay.
    assert_eq!(clear_settled(&mut history, &policy), 2);
    let texts = texts(&history);
    assert!(texts[0].starts_with(STUB), "{}", texts[0]);
    assert!(
        texts[0].contains(r#"query {"name":"library.search""#),
        "{}",
        texts[0]
    );
    assert_eq!(texts[1], "{\"open\":0}");
    assert!(texts[2].starts_with(STUB));
    assert_eq!(texts[4], "{\"open\":0}");
    // Cleared once only.
    assert_eq!(clear_settled(&mut history, &policy), 0);
    Ok(())
}

#[test]
fn settled_replies_count_the_bytes_their_json_strings_send() -> Fallible {
    let ascii: String = (0u8..=127).map(char::from).collect();
    for sample in ["", &ascii, "éΩ📐"] {
        assert_eq!(json_string_bytes(sample), serde_json::to_vec(sample)?.len());
    }

    let escaped = json!({"items": vec![r#"a"b\c"#; 300]}).to_string();
    let policy = Policy {
        keep_rounds: 1,
        bulky_chars: 1_500,
        batch_chars: serde_json::to_vec(&escaped)?.len(),
        ..Policy::KEEP_ALL
    };
    // Only the retired round counts. With the same unescaped byte length,
    // the structured reply meets the batch budget and the plain one stays.
    let run = |text: String| {
        let mut history = vec![
            calls(&[("old", "query", json!({"name":"library.search"}))]),
            results(&[("old", text)]),
            calls(&[("recent", "query", json!({"name":"project.inspect"}))]),
            results(&[("recent", escaped.clone())]),
        ];
        let cleared = clear_settled(&mut history, &policy);
        assert_eq!(texts(&history)[1], escaped);
        cleared
    };
    assert_eq!(run("x".repeat(escaped.len())), 0);
    assert_eq!(run(escaped.clone()), 1);
    Ok(())
}

#[test]
fn rehearsal_status_survives_clearing_its_reply() {
    let input = json!({"expected_revision":2, "operations":[{"op":"layout.add_via"}]});
    let reply = json!({"dry_run":true, "revision":2, "changes":{"added":{"vias":[40]}}});
    let mut history = vec![
        calls(&[("plan", "apply", input)]),
        results(&[("plan", reply.to_string())]),
    ];
    for _ in 0..2 {
        let kept = record(&history);
        assert!(kept.contains("Rehearsed"), "{kept}");
        assert!(
            !kept.contains("Committed") && !kept.contains("→ done"),
            "{kept}"
        );
        clear_before(&mut history, 2, |_| true);
    }
}

#[test]
fn condensing_keeps_the_ids_of_edits_and_the_person_s_words_and_drops_listings() -> Fallible {
    let place =
        json!({"expected_revision": 3, "operations": [{"op": "component.place", "params": {}}]});
    let placed = json!({"revision": 4, "outcomes": [{"instance_placed": {
        "instance": 12, "occurrence": 20, "designator": "U1"}}], "padding": "y".repeat(800)});
    let mut history = vec![
        user("The window shows: {…}\n\nPlace U1 and route it."),
        calls(&[("a", "query", json!({"name": "project.inspect"}))]),
        results(&[("a", bulky(60))]),
        calls(&[("b", "apply", place)]),
        results(&[("b", placed.to_string())]),
        answer("Placed U1."),
        user("Now route."),
        calls(&[("c", "query", json!({"name": "project.issues"}))]),
        results(&[("c", bulky(10))]),
    ];
    let estimate = |h: &[Message]| {
        crate::usage::estimated_tokens(
            h.iter()
                .map(|m| crate::model::appended_chars(&m.content))
                .sum::<u64>(),
        )
    };
    // Below the trigger nothing changes.
    let before = history.clone();
    assert_eq!(
        condense(
            &mut history,
            &crate::chat::tests::config()?.policy,
            1_000_000,
            &estimate
        ),
        None
    );
    assert_eq!(history, before);
    // The last round (the issues query) stays.
    let policy = Policy {
        keep_rounds: 1,
        ..crate::chat::tests::config()?.policy
    };
    let condensed = condense(&mut history, &policy, 4_000, &estimate).ok_or("not condensed")?;
    assert_eq!(condensed.cleared, 2);
    assert!(condensed.after_tokens < condensed.before_tokens);
    let record = condensed.record.unwrap_or_default();
    assert!(record.contains("Place U1 and route it."), "{record}");
    assert!(!record.contains("The window shows"), "{record}");
    assert!(record.contains("designator \"U1\""), "{record}");
    assert!(record.contains("occurrence 20"), "{record}");
    // The edit's stub keeps what it made; the person's words stay.
    let texts = texts(&history);
    assert!(
        texts[1].starts_with(STUB) && texts[1].contains("instance 12"),
        "{}",
        texts[1]
    );
    assert_eq!(history[6], user("Now route."));
    Ok(())
}

/// A model that summarises.
struct Summariser(Option<String>);

impl ModelBackend for Summariser {
    fn label(&self) -> String {
        "summariser".into()
    }
    fn send(&mut self, request: &ModelRequest<'_>) -> crate::Result<ModelReply> {
        assert!(request.tools.is_empty());
        self.0 = request
            .messages
            .first()
            .and_then(|m| match m.content.first() {
                Some(Part::Text { text, .. }) => Some(text.clone()),
                _ => None,
            });
        Ok(ModelReply {
            model: "s".into(),
            content: vec![Part::text("The person wants a 3.3 V supply; U1 is placed.")],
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

#[test]
fn a_summary_replaces_the_earlier_turns_with_the_record_and_keeps_the_latest() -> Fallible {
    let mut history = vec![
        user("Build a 3.3 V supply."),
        calls(&[("a", "apply", json!({"operations": []}))]),
        results(&[(
            "a",
            json!({"outcomes": [{"designator": "U1", "instance": 12}]}).to_string(),
        )]),
        answer("Placed U1."),
        user("Now route it."),
    ];
    let mut model = Summariser(None);
    let done = summarise(&mut history, "Condense.", 1_000, None, None, |request| {
        model.send(request).ok()
    });
    let (turns, kept) = done.ok_or("no summary")?;
    assert_eq!(turns, 1);
    assert!(
        kept.contains("U1 is placed") && kept.contains("instance 12"),
        "{kept}"
    );
    // One message: the record, then the latest words, unchanged.
    assert_eq!(history.len(), 1);
    assert!(matches!(&history[0].content[0], Part::Text { text, .. } if text.starts_with(RECORD)));
    assert!(matches!(&history[0].content[1], Part::Text { text, .. } if text == "Now route it."));
    // The summariser read the record and the transcript.
    assert!(model.0.is_some_and(|t| t.contains("Build a 3.3 V supply.")));
    // A later summary carries the earlier record's lines.
    history.push(answer("Routed."));
    history.push(user("Check it."));
    let again = summarise(&mut history, "Condense.", 1_000, None, None, |request| {
        Summariser(None).send(request).ok()
    });
    assert!(again.is_some_and(
        |(_, kept)| kept.contains("instance 12") && kept.contains("Build a 3.3 V supply.")
    ));
    Ok(())
}

#[test]
fn summarise_carries_ai_mode_and_hub_project() -> Fallible {
    let mut history = vec![
        user("Build an NDA power board."),
        answer("Drafted schematic."),
        user("Now route it."),
    ];
    let mut seen_mode: Option<String> = None;
    let mut seen_project: Option<String> = None;
    let done = summarise(
        &mut history,
        "Condense.",
        1_000,
        Some(crate::model::AiPrivacyMode::EuSovereign),
        Some("org/nda-board"),
        |request| {
            seen_mode = request.ai_mode.map(str::to_owned);
            seen_project = request.hub_project.map(str::to_owned);
            Summariser(None).send(request).ok()
        },
    );
    assert!(done.is_some());
    assert_eq!(seen_mode.as_deref(), Some("eu-sovereign"));
    assert_eq!(seen_project.as_deref(), Some("org/nda-board"));
    Ok(())
}

#[test]
fn small_reply_budgets_keep_contracts_and_approval_steps_whole() {
    let contract = json!({"class":"ask","person":"approval","reach":["files","runtime"],
        "name":"project.save","full":{"name":"project.save","detail":"full"}});
    for (verb, input) in [
        ("describe", json!({"name":"project.save"})),
        ("query", json!({"name":"project.schema"})),
        ("find", json!({"text":"save"})),
    ] {
        assert_eq!(
            reply_text(verb, &input, contract.clone(), 1),
            contract.to_string()
        );
    }
}

#[test]
fn every_model_surface_view_shows_the_catalogs_permission_declarations() -> Fallible {
    use crate::harness::{HarnessProfile, SurfaceStrategy};
    use sparksmith_automation::{
        Grant, Session,
        front::NoOne,
        session::{SchemaDetail, metadata},
    };
    use sparksmith_io::shipped::ShippedLibrary;
    let grant = Grant::default();
    let mut session = Session::default();
    let mut agent = crate::verbs::Agent {
        session: &mut session,
        grant: &grant,
        window: None,
        turn: None,
        asker: &mut NoOne,
    };
    let mut profile = HarnessProfile::load(&ShippedLibrary::locate()?, None, "compact")?;
    for detail in [SchemaDetail::Input, SchemaDetail::Full] {
        profile.surface_view.strategy = detail;
        for name in ["project.inspect", "project.save", "library.pinout_apply"] {
            let meta = metadata::find(name).ok_or("entry")?;
            let mut args = json!({"name":name});
            profile.surface_view.apply("describe", &mut args);
            let answer = agent.verb("describe", args.clone());
            assert_eq!(answer["ok"], true, "{answer}");
            let described: Value =
                serde_json::from_str(&reply_text("describe", &args, answer["result"].clone(), 1))?;
            assert_eq!(described.get("class"), Some(&json!(meta.class)), "{name}");
            assert_eq!(described.get("person"), Some(&json!(meta.person)), "{name}");
            assert_eq!(
                described.get("reach"),
                Some(&json!(meta.reach.iter().collect::<Vec<_>>())),
                "{name}"
            );
            assert_eq!(
                described.get("asks_with_path").and_then(Value::as_bool),
                meta.takes_path.then_some(true),
                "{name}"
            );
        }
    }
    let args = json!({"name":"project.schema","params":{"name":"project.save","detail":"full"}});
    let answer = agent.verb("query", args.clone());
    assert_eq!(answer["ok"], true, "{answer}");
    let queried: Value =
        serde_json::from_str(&reply_text("query", &args, answer["result"].clone(), 1))?;
    assert_eq!(queried["matches"][0]["person"], "approval");
    assert_eq!(queried["matches"][0]["reach"], json!(["files"]));
    let page = json!({"name":"project.save","def":"part","schema":{}});
    assert_eq!(
        reply_text(
            "describe",
            &json!({"name":"project.save","def":"part"}),
            page.clone(),
            1
        ),
        page.to_string()
    );
    Ok(())
}

#[test]
fn repeated_describe_replies_deduplicate_earlier_copies() -> Fallible {
    let policy = crate::chat::tests::config()?.policy;
    let req = json!({"name": "layout.autoroute"});
    let schema_reply = json!({"name": "layout.autoroute", "schema": "x".repeat(2_000)}).to_string();
    let mut history = vec![
        user("Route the board."),
        calls(&[("d1", "describe", req.clone())]),
        results(&[("d1", schema_reply.clone())]),
        calls(&[("d2", "describe", req)]),
        results(&[("d2", schema_reply.clone())]),
    ];

    assert_eq!(clear_settled(&mut history, &policy), 1);
    let replies = texts(&history);
    assert!(
        replies[0].starts_with(STUB),
        "earlier duplicate should be cleared: {}",
        replies[0]
    );
    assert_eq!(
        replies[1], schema_reply,
        "latest describe reply must stay verbatim"
    );
    // Second pass is a no-op.
    assert_eq!(clear_settled(&mut history, &policy), 0);
    Ok(())
}

#[test]
fn datasheet_text_and_page_replies_clear_after_one_round_while_current_round_stays_verbatim()
-> Fallible {
    let policy = crate::chat::tests::config()?.policy;
    let page_text = json!({
        "document": "exr22.pdf",
        "text": "PIN 1 VIN, PIN 2 GND. ".repeat(400),
    })
    .to_string();
    let page_image_text = json!({
        "document": "exr22.pdf",
        "page": 4,
        "text": "Pinout drawing",
    })
    .to_string();
    let image = crate::model::Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    };
    let mut history = vec![
        user("Build from @exr22.pdf."),
        calls(&[
            (
                "doc1",
                "query",
                json!({"name": "assist.document_text", "params": {"document": "exr22.pdf", "pages": "3"}}),
            ),
            (
                "doc2",
                "query",
                json!({"name": "assist.document_page", "params": {"document": "exr22.pdf", "page": 4}}),
            ),
        ]),
        Message {
            role: Role::User,
            content: vec![
                Part::ToolResult {
                    call_id: "doc1".into(),
                    text: page_text.clone(),
                    error: false,
                    images: Vec::new(),
                },
                Part::ToolResult {
                    call_id: "doc2".into(),
                    text: page_image_text.clone(),
                    error: false,
                    images: vec![image.clone()],
                },
            ],
        },
    ];
    // Current round (not yet read by the model): both replies stay verbatim.
    assert_eq!(clear_settled(&mut history, &policy), 0);
    assert_eq!(texts(&history), vec![page_text.clone(), page_image_text]);

    // Once the model reads them and moves on to the next tool call (even another datasheet page),
    // the previous round's datasheet replies clear immediately while the new round stays verbatim.
    let next_page = json!({
        "document": "exr22.pdf",
        "text": "Recommended layout. ".repeat(400),
    })
    .to_string();
    history.push(calls(&[(
        "doc3",
        "query",
        json!({"name": "assist.document_text", "params": {"document": "exr22.pdf", "pages": "5"}}),
    )]));
    history.push(results(&[("doc3", next_page.clone())]));

    // KEEP_ALL must remain untouched.
    assert_eq!(clear_settled(&mut history, &Policy::KEEP_ALL), 0);
    assert_eq!(texts(&history)[0], page_text);

    assert_eq!(clear_settled(&mut history, &policy), 2);
    let replies = texts(&history);
    assert!(
        replies[0].starts_with(STUB)
            && replies[0].contains("exr22.pdf")
            && replies[0].contains("pages 3")
            && replies[0].contains("assist.document_text"),
        "{}",
        replies[0]
    );
    assert!(
        replies[1].starts_with(STUB)
            && replies[1].contains("exr22.pdf")
            && replies[1].contains("page 4")
            && replies[1].contains("1 image")
            && replies[1].contains("assist.document_page"),
        "{}",
        replies[1]
    );
    // Rendered page images were dropped from the cleared result.
    let cleared_images: usize = history[2]
        .content
        .iter()
        .map(|p| match p {
            Part::ToolResult { images, .. } => images.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(cleared_images, 0);
    // Current round stays verbatim.
    assert_eq!(replies[2], next_page);
    // Second pass is a no-op.
    assert_eq!(clear_settled(&mut history, &policy), 0);

    // Once the model answers with text and the person starts the next turn, doc3 clears too.
    history.push(answer("Pin 1 is VIN; layout notes read."));
    history.push(user("Now place the parts."));
    assert_eq!(clear_settled(&mut history, &policy), 1);
    assert!(texts(&history)[2].starts_with(STUB));
    assert!(texts(&history)[2].contains("pages 5"));
    Ok(())
}

#[test]
fn mid_step_folding_keeps_300_round_autonomous_step_below_window_across_sizes_without_synthetic_keys()
-> Fallible {
    let estimate = |h: &[Message]| -> u64 {
        crate::usage::estimated_tokens(
            h.iter()
                .map(|m| crate::model::appended_chars(&m.content))
                .sum::<u64>(),
        )
        .saturating_add(2_000)
    };
    let base_policy = crate::chat::tests::config()?.policy;

    for context_tokens in [32_768u64, 65_536, 131_072, 200_000] {
        let policy = Policy {
            window_tokens: u64::MAX,
            ..base_policy
        };
        let mut history = vec![user(
            "Build a 4-layer USB-C sensor board end to end with clean routing.",
        )];
        let mut fold_count = 0usize;
        let mut peak_tokens = 0u64;

        for round in 1usize..=300 {
            let designator = if round == 1 {
                "U1".to_owned()
            } else {
                format!("R{round}")
            };
            // Bulky assistant `apply` tool-call argument payload (~1.1 KB) with a small
            // (< 400 char) reply — the exact shape that caused the 608-turn context wall.
            let apply_input = json!({
                "expected_revision": round - 1,
                "operations": [
                    {
                        "op": "component.place",
                        "params": {
                            "designator": designator,
                            "component": round,
                            "x": (round as f64) * 1.25,
                            "y": ((round % 20) as f64) * 2.5,
                            "notes": "decoupling and interface placement batch ".repeat(26),
                        }
                    }
                ]
            });
            let small_reply = json!({
                "revision": round,
                "changes": {"added": {"instances": [round]}},
                "outcomes": [{"instance_placed": {
                    "instance": round,
                    "designator": designator,
                }}]
            })
            .to_string();
            assert!(
                small_reply.len() <= SMALL_REPLY,
                "test requires small replies so reply clearing alone cannot free context"
            );

            let call_id = format!("c_{round}");
            history.push(calls(&[(&call_id, "apply", apply_input)]));
            history.push(results(&[(&call_id, small_reply)]));

            if let Some(condensed) = condense(&mut history, &policy, context_tokens, &estimate) {
                fold_count += 1;
                assert!(
                    condensed.after_tokens < condensed.before_tokens,
                    "window {context_tokens} round {round}: condense must shrink prompt"
                );
            }

            let cur = estimate(&history);
            peak_tokens = peak_tokens.max(cur);
            assert!(
                cur < context_tokens,
                "window {context_tokens} round {round}: prompt {cur} must stay strictly below {context_tokens}"
            );

            // CRITICAL INVARIANT: zero `_condensed` keys ever appear in assistant tool calls,
            // and Role::User / Role::Assistant alternation stays strictly intact.
            assert_eq!(history[0].role, Role::User);
            for (idx, msg) in history.iter().enumerate() {
                if idx > 0 {
                    let expected_role = if idx % 2 == 1 {
                        Role::Assistant
                    } else {
                        Role::User
                    };
                    assert_eq!(
                        msg.role, expected_role,
                        "window {context_tokens} round {round}: broken role alternation at {idx}"
                    );
                }
                for part in &msg.content {
                    if let Part::ToolCall { input, .. } = part {
                        let serialized = input.to_string();
                        assert!(
                            !serialized.contains("_condensed"),
                            "synthetic _condensed key leaked into assistant tool call: {serialized}"
                        );
                    }
                }
            }
        }

        // Smaller windows (32k, 64k, 131k) MUST have exercised mid-step folding.
        if context_tokens <= 131_072 {
            assert!(
                fold_count > 0,
                "expected mid-step folding to fire on {context_tokens}-token window"
            );
            let Part::Text { text: kept, .. } = &history[0].content[0] else {
                return Err("expected [Kept record] at history[0].content[0]".into());
            };
            assert!(kept.starts_with(RECORD), "missing [Kept record]: {kept}");
            assert!(
                kept.contains("Last revision seen:"),
                "missing revision in [Kept record]: {kept}"
            );
            assert!(
                kept.contains("U1") || kept.contains("instance 1"),
                "early designator/id must survive folding: {kept}"
            );
            assert!(
                kept.contains("designator \"R"),
                "folded edit designators must be preserved: {kept}"
            );
            // Initial user prompt stays verbatim right after `[Kept record]`.
            assert!(
                history[0]
                    .content
                    .iter()
                    .any(|p| matches!(p, Part::Text { text, .. } if text.contains("4-layer USB-C sensor board"))),
                "initial user prompt must remain intact after folding"
            );
        }
        assert!(peak_tokens < context_tokens);
    }
    Ok(())
}

#[test]
fn mid_step_folding_hysteresis_keeps_prefix_immutable_for_next_20_turns() -> Fallible {
    let context_tokens = 131_072u64;
    let policy = Policy {
        window_tokens: u64::MAX,
        ..crate::chat::tests::config()?.policy
    };
    // Simulate a realistic calibrated estimator (1.35x raw char estimate + fixed overhead).
    let estimate = |h: &[Message]| -> u64 {
        let raw = crate::usage::estimated_tokens(
            h.iter()
                .map(|m| crate::model::appended_chars(&m.content))
                .sum::<u64>(),
        );
        ((raw as f64) * 1.35) as u64 + 6_000
    };

    let mut history = vec![user(
        "Build a dense 4-layer USB-C wearable board with PMIC, IMU, BLE, and ESD protection.",
    )];
    let mut round = 0usize;
    let mut first_fold_round = None;

    // Grow conversation until mid-step folding fires at >= 80% of window.
    while first_fold_round.is_none() && round < 400 {
        round += 1;
        let apply_input = json!({
            "expected_revision": round - 1,
            "operations": [{
                "op": "component.place",
                "params": {
                    "designator": format!("U{round}"),
                    "notes": "subcircuit placement batch ".repeat(40),
                }
            }]
        });
        let small_reply = json!({
            "revision": round,
            "changes": {"added": {"instances": [round]}},
            "outcomes": [{"instance_placed": {"instance": round, "designator": format!("U{round}")}}]
        })
        .to_string();
        let call_id = format!("r_{round}");
        history.push(calls(&[(&call_id, "apply", apply_input)]));
        history.push(results(&[(&call_id, small_reply)]));

        if let Some(condensed) = condense(&mut history, &policy, context_tokens, &estimate) {
            first_fold_round = Some(round);
            let target_tokens = (MID_STEP_FOLD_TARGET * context_tokens as f64) as u64;
            assert!(
                condensed.after_tokens <= target_tokens,
                "fold at round {round} must drop to <= 55% ({target_tokens}), got {}",
                condensed.after_tokens
            );
        }
    }

    let fold_round = first_fold_round.ok_or("mid-step folding never triggered at 80%")?;
    let frozen_prefix = history.clone();
    let frozen_len = frozen_prefix.len();

    // The next 20 turns must NOT trigger another fold or mutate the frozen prefix,
    // preserving 100% KV-cache prefix immutability.
    for delta in 1usize..=20 {
        let r = fold_round + delta;
        let apply_input = json!({
            "expected_revision": r - 1,
            "operations": [{
                "op": "component.place",
                "params": {
                    "designator": format!("C{r}"),
                    "notes": "decoupling capacitor placement ".repeat(30),
                }
            }]
        });
        let reply = json!({
            "revision": r,
            "changes": {"added": {"instances": [r]}},
            "outcomes": [{"instance_placed": {"instance": r, "designator": format!("C{r}")}}],
            "summary": "placed cleanly ".repeat(35),
        })
        .to_string();
        let call_id = format!("r_{r}");
        history.push(calls(&[(&call_id, "apply", apply_input)]));
        history.push(results(&[(&call_id, reply)]));

        let res = condense(&mut history, &policy, context_tokens, &estimate);
        assert_eq!(
            res, None,
            "turn +{delta} after fold must NOT re-trigger condense/fold (KV-cache thrash)"
        );
        assert_eq!(
            &history[..frozen_len],
            frozen_prefix.as_slice(),
            "turn +{delta} mutated the frozen KV-cache prefix"
        );
    }
    Ok(())
}

#[test]
fn describe_full_schema_bomb_is_capped_with_warning_while_small_describe_stays_whole() {
    let huge_schema = json!({
        "name": "board.edit",
        "class": "edit",
        "schema": {
            "properties": (0..250)
                .map(|i| (format!("field_{i}"), json!({"type": "string", "description": "x".repeat(160)})))
                .collect::<serde_json::Map<String, Value>>()
        }
    });
    let raw_len = huge_schema.to_string().len();
    assert!(raw_len > DESCRIBE_FULL_WARN_BYTES * 2, "raw_len={raw_len}");
    let rendered = reply_text(
        "describe",
        &json!({"name": "board.edit", "detail": "full"}),
        huge_schema,
        12_000,
    );
    assert!(
        rendered.len() <= DESCRIBE_FULL_WARN_BYTES,
        "expected capped describe <= {DESCRIBE_FULL_WARN_BYTES} bytes, got {}",
        rendered.len()
    );
    assert!(
        rendered.contains("detail: \\\"input\\\"")
            || rendered.contains("detail: \"input\"")
            || rendered.contains("_warning")
            || rendered.contains("_shortened"),
        "expected cap warning in rendered describe: {}",
        &rendered[..rendered.len().min(400)]
    );
}

#[test]
fn actionable_tool_error_hints_cover_scope_project_issues_and_wire_to_board() {
    let mut err1 = json!({"code": "malformed_request", "message": "unknown variant `project`"});
    enrich_tool_error(
        "apply",
        &json!({
            "expected_revision": 1,
            "operations": [{
                "op": "library.generate_part",
                "params": {"scope": "project", "generator": "chip", "preset": "chip-resistor-0603"}
            }]
        }),
        &mut err1,
    );
    let hint1 = err1["hint"].as_str().unwrap_or_default();
    assert!(
        hint1.contains("component") && hint1.contains("package"),
        "expected scope component/package hint, got {err1}"
    );

    let mut err2 = json!({"code": "malformed_request", "message": "invalid scope"});
    enrich_tool_error(
        "query",
        &json!({"name": "project.issues", "params": {"scope": {"kind": "schematic"}}}),
        &mut err2,
    );
    let hint2 = err2["hint"].as_str().unwrap_or_default();
    assert!(
        hint2.contains("area") && hint2.contains("schematic"),
        "expected area schematic hint, got {err2}"
    );

    let mut err3 = json!({"code": "invalid_input", "message": "tab width out of range"});
    enrich_tool_error(
        "apply",
        &json!({
            "expected_revision": 1,
            "operations": [{
                "op": "library.generate_part",
                "params": {"scope": "component", "generator": "wire-to-board", "params": {"pitch": 2.0}}
            }]
        }),
        &mut err3,
    );
    let hint3 = err3["hint"].as_str().unwrap_or_default();
    assert!(
        hint3.contains("preset") && hint3.contains("wire-to-board"),
        "expected wire-to-board preset hint, got {err3}"
    );
}

#[test]
fn prefix_watermark_keeps_early_history_sha256_byte_identical_across_turns() -> Fallible {
    use sha2::{Digest, Sha256};

    let hash_prefix = |msgs: &[Message]| -> Vec<u8> {
        let bytes = serde_json::to_vec(msgs).unwrap_or_default();
        Sha256::digest(&bytes).to_vec()
    };

    let policy = Policy {
        keep_rounds: 1,
        bulky_chars: 1_500,
        batch_chars: 2_000,
        ..crate::chat::tests::config()?.policy
    };
    let mut watermark = PrefixWatermark::new(6);
    let mut history = vec![user("Design a 4-layer USB-C telemetry board.")];
    let mut frozen_snapshots: Vec<(usize, Vec<u8>)> = Vec::new();

    for round in 1usize..=16 {
        let id = format!("r{round}");
        if round % 3 == 0 {
            history.push(calls(&[(
                &id,
                "describe",
                json!({"name": "plan.area_add"}),
            )]));
            history.push(results(&[(
                &id,
                json!({"schema": "s".repeat(2_000)}).to_string(),
            )]));
        } else {
            history.push(calls(&[(
                &id,
                "query",
                json!({"name": "library.search", "params": {"query": format!("part-{round}")}}),
            )]));
            history.push(results(&[(&id, bulky(40))]));
        }

        let _ = clear_settled_with_watermark(&mut history, &policy, &mut watermark);

        // Every previously frozen prefix `history[0..w]` MUST remain SHA-256 byte-identical!
        for &(w, ref expected_sha) in &frozen_snapshots {
            assert_eq!(
                hash_prefix(&history[..w]),
                *expected_sha,
                "round {round} retroactively mutated frozen prefix history[0..{w}]"
            );
        }
        let w = watermark.watermark();
        if w > 0 && frozen_snapshots.last().is_none_or(|(prev, _)| *prev != w) {
            frozen_snapshots.push((w, hash_prefix(&history[..w])));
        }
    }

    assert!(
        frozen_snapshots.len() >= 3,
        "expected multiple stride-aligned watermark checkpoints across 16 rounds, got {}",
        frozen_snapshots.len()
    );
    Ok(())
}
