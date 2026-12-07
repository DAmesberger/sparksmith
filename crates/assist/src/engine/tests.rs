//! The host loop on the step fixture's module (`crates/step-fixture`, a toy
//! part design), which runs under wasmi as any plugin does, and on small
//! scripted steppers for the wire's rules.
use super::*;
use crate::settings::PluginLimits;
use serde_json::{Value, json};
use sparksmith_generator_abi::step::{
    Decision, Event, Host as HostFacts, Outcome, Output, Refusal, Request, Status, Usage, Waits,
    limits,
};
use sparksmith_generators::{Limits, WasmiRuntime};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The fixture's committed module: what `cargo xtask generators check`
/// holds its source to.
fn fixture() -> Fallible<Vec<u8>> {
    let path = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../step-fixture/module/step-fixture.wasm");
    std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()).into())
}

/// Everything outside the plugin, deterministic: a surface whose pinout
/// check refuses a set number of times, a model that answers by request,
/// and a person who answers every decision from a script.
#[derive(Default)]
struct World {
    /// The pin count the model gives on each request (the last repeats).
    model_counts: Vec<u32>,
    check_refusals: u32,
    calls: Vec<String>,
    /// The values each model request carried.
    model_values: Vec<Value>,
    /// What the model was given to read, per request.
    model_context: Vec<usize>,
    shown: Vec<(u32, String)>,
    /// Decisions shown and not yet answered.
    asked: Vec<(u32, String)>,
    labels: Vec<String>,
    /// Stop is pressed while this call (by its number, from 1) is out.
    stop_at_call: Option<(usize, &'static AtomicBool)>,
    /// The person goes away instead of answering.
    gone: bool,
    revision: Option<u64>,
    /// The run as it was after each step: what a host keeps.
    kept: Vec<String>,
    /// How many more calls the window refuses as busy (a question is
    /// open in it), and what each wait was told and how the waits ended.
    busy: u32,
    window_waits: Vec<String>,
    window_freed: u32,
    /// The person presses Stop while a call waits for the window.
    stop_while_busy: bool,
}

impl World {
    fn new(model_counts: &[u32], check_refusals: u32) -> Self {
        Self {
            model_counts: model_counts.to_vec(),
            check_refusals,
            ..Self::default()
        }
    }
}

impl Host for World {
    fn call(&mut self, entry: &str, _params: Value, _dry_run: bool) -> Called {
        self.calls.push(entry.to_owned());
        if self.busy > 0 {
            self.busy -= 1;
            return Called {
                result: Err(Refusal {
                    code: "live.busy".into(),
                    message: "The window is asking whether to recover an earlier session".into(),
                }),
                revision: self.revision,
            };
        }
        if let Some((n, stop)) = self.stop_at_call
            && self.calls.len() == n
        {
            stop.store(true, Ordering::Relaxed);
        }
        let result = match entry {
            "assist.document_text" => Ok(json!({"text": "PIN 1 IN, PIN 2 GND, PIN 3 EN …"})),
            "library.pinout_preview" if self.check_refusals > 0 => {
                self.check_refusals -= 1;
                Err(Refusal {
                    code: "pinout.blocking".into(),
                    message: "Pin 4 has no function; a no-connect pin is of class device_nc."
                        .into(),
                })
            }
            "library.pinout_preview" => Ok(json!({"findings": []})),
            _ => Ok(json!({"made": true})),
        };
        Called {
            result,
            revision: self.revision,
        }
    }

    fn data(&mut self, file: &str) -> Result<Value, Refusal> {
        Err(Refusal {
            code: "host.unavailable".into(),
            message: format!("This world has no file {file}."),
        })
    }

    fn model(&mut self, ask: &ModelAsk<'_>) -> ModelAnswered {
        self.model_values.push(ask.values.clone());
        self.model_context.push(ask.context.len());
        let n = self.model_values.len();
        let count = self
            .model_counts
            .get(n - 1)
            .or(self.model_counts.last())
            .copied()
            .unwrap_or(0);
        ModelAnswered {
            answers: vec![json!({"count": count})],
            refusals: Vec::new(),
            usage: Usage {
                requests: 1,
                input_tokens: 9_000,
                output_tokens: 400,
            },
            samples: Vec::new(),
            reasoning: super::drive::Reasoning::default(),
            ..ModelAnswered::default()
        }
    }

    fn show(&mut self, shown: &Shown<'_>) {
        if let Shown::Decision { id, decision, .. } = shown {
            self.shown.push((*id, decision.id.clone()));
            self.asked.push((*id, decision.kind.clone()));
        }
    }

    fn close(&mut self, _id: u32) {}

    fn wait(&mut self, _open: &[(u32, Open)]) -> Waited {
        if self.gone || self.asked.is_empty() {
            return Waited::Gone;
        }
        let (id, kind) = self.asked.remove(0);
        let choice = if kind == "pin.table" {
            "again"
        } else {
            "tabbed"
        };
        Waited::Did {
            id,
            action: "choose".into(),
            values: json!({"value": choice}),
        }
    }

    fn checkpoint(&mut self, label: &str) -> Result<(), String> {
        self.labels.push(label.to_owned());
        Ok(())
    }

    fn window_busy(&mut self, why: &str) -> WindowWait {
        self.window_waits.push(why.to_owned());
        if self.stop_while_busy {
            WindowWait::Stop
        } else {
            WindowWait::Retry
        }
    }

    fn window_free(&mut self) {
        self.window_freed += 1;
    }

    fn revision(&mut self) -> Option<u64> {
        self.revision
    }

    fn stepped(&mut self, run: &Run) {
        self.kept
            .push(serde_json::to_string(run).unwrap_or_default());
    }
}

fn begin(max_attempts: u32) -> Start {
    Start {
        inputs: json!({
            "part": "TLV75733PDBVR", "terminals": 5,
            "datasheets": [{"title": "tlv757p.pdf", "pages": 40}]}),
        policies: json!({"decisions": {"pin.table": {"attempts": max_attempts}}, "format": 1})
            .to_string(),
        host: HostFacts {
            window: true,
            vision: true,
        },
        via: String::new(),
    }
}

fn made(end: &End) -> bool {
    matches!(end, End::Ended(ended) if ended.outcome == Outcome::Made)
}

#[test]
fn a_run_loops_on_a_refusing_check_asks_the_person_and_makes_the_part_once() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    module.describe_harness().map_err(|f| f.to_string())?;
    let mut world = World::new(&[5], 2);
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(3),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    // Two pages read, then the pin table three times: the engine's check
    // refused it twice, and the plugin asked again with the refusal.
    assert_eq!(
        world.calls,
        [
            "assist.document_text",
            "assist.document_text",
            "library.pinout_preview",
            "library.pinout_preview",
            "library.pinout_preview",
            "library.generate_part"
        ]
    );
    assert_eq!(world.model_values.len(), 3);
    assert_eq!(world.model_values[0]["note"], "");
    assert!(
        world.model_values[2]["note"]
            .as_str()
            .is_some_and(|note| note.contains("Pin 4 has no function"))
    );
    // The model read both pages each time, by the handles of their replies.
    assert_eq!(world.model_context, [2, 2, 2]);
    // The person was asked once, for the generator.
    assert_eq!(world.shown.len(), 1);
    assert_eq!(world.shown[0].1, "package/generator");
    // The ledger is the host's: the pin table, twice verified, and the
    // person's choice. The state holds no decision.
    let table = run.ledger.get("pins/table").ok_or("no pin table")?;
    assert_eq!(table.status, Status::Settled);
    assert_eq!(
        table.answer.as_ref().map(|a| a.verified.len()),
        Some(2),
        "{table:?}"
    );
    let generator = run.ledger.get("package/generator").ok_or("no generator")?;
    assert_eq!(
        generator
            .answer
            .as_ref()
            .map(|a| (a.value.as_str(), a.by.as_str())),
        Some(("tabbed", "person"))
    );
    assert!(!run.state().contains("\"question\""), "{}", run.state());
    assert_eq!(world.labels.len(), 1);
    assert!(run.open().is_empty());
    assert_eq!(run.steps(), 11);
    assert!(run.rows().iter().all(|row| row.fuel > 0));

    // The record replays with no model and no surface: the same states
    // and requests, also in another runtime.
    replay(&module, run.rows())?;
    let other = WasmiRuntime::new(Limits::DEFAULT);
    replay(
        &other.load(&fixture()?).map_err(|f| f.to_string())?,
        run.rows(),
    )?;
    // A row that is not what the plugin does is found.
    let mut rows = run.rows().to_vec();
    rows[4].requests.clear();
    assert!(replay(&module, &rows).is_err_and(|why| why.contains("step 5")));
    Ok(())
}

#[test]
fn stop_ends_the_run_cancelled_and_a_late_reply_is_not_delivered() -> Fallible {
    static STOP: AtomicBool = AtomicBool::new(false);
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    // Stop is pressed while the second pinout check is out.
    let mut world = World::new(&[5], 2);
    world.stop_at_call = Some((4, &STOP));
    let mut run = Run::new();
    let end = start(&mut run, &module, &mut world, begin(3), &STOP);
    let End::Ended(ended) = &end else {
        return Err(format!("{end:?}").into());
    };
    assert_eq!(ended.outcome, Outcome::Cancelled);
    assert!(run.open().is_empty());
    assert!(!world.calls.iter().any(|c| c == "library.generate_part"));
    // The reply that came after Stop reached no step.
    let last = run.rows().last().ok_or("no rows")?;
    assert_eq!(last.event, Event::Cancel);
    let replies_to_checks = run
        .rows()
        .iter()
        .filter(|row| {
            matches!(
                &row.event,
                Event::Reply {
                    refusal: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(replies_to_checks, 1);
    // Nothing more is delivered to a run that has ended.
    let late = run.deliver(
        &module,
        Event::Reply {
            id: 9,
            handle: String::new(),
            view: String::new(),
            cut: false,
            revision: None,
            refusal: None,
        },
    )?;
    assert!(late.is_empty());
    Ok(())
}

#[test]
fn a_run_goes_on_after_a_restart_from_what_the_host_kept() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let mut whole = World::new(&[5], 2);
    let mut run = Run::new();
    assert!(made(&start(
        &mut run,
        &module,
        &mut whole,
        begin(3),
        &AtomicBool::new(false)
    )));

    // The host dies with the first model request out: what it kept after
    // the step that asked for it is all a new process has.
    let kept = whole.kept.get(2).ok_or("no third step")?;
    let other = WasmiRuntime::new(Limits::DEFAULT);
    let module = other.load(&fixture()?).map_err(|f| f.to_string())?;
    let mut restored: Run = serde_json::from_str(kept)?;
    assert!(restored.open().values().eq([&Open::Model]));
    let mut world = World::new(&[5], 2);
    let end = resume(&mut restored, &module, &mut world, &AtomicBool::new(false));
    assert!(made(&end), "{end:?}");
    // Resume said again what was open and changed nothing.
    let first = restored.rows().first().ok_or("no rows")?;
    assert_eq!(first.event, Event::Resume);
    assert!(matches!(first.requests.as_slice(), [Request::Model { .. }]));
    // The run ends where the uninterrupted one did, byte for byte, with
    // the same ledger, and the part was made once.
    assert_eq!(restored.state(), run.state());
    assert_eq!(restored.ledger, run.ledger);
    assert_eq!(
        world
            .calls
            .iter()
            .filter(|c| *c == "library.generate_part")
            .count(),
        1
    );
    assert!(!world.calls.iter().any(|c| c == "assist.document_text"));
    Ok(())
}

#[test]
fn a_run_whose_person_is_gone_waits_with_its_state_kept() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let mut world = World::new(&[5], 0);
    world.gone = true;
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(3),
        &AtomicBool::new(false),
    );
    assert_eq!(end, End::Waiting);
    assert!(run.open().values().eq([&Open::Decide]));
    // When somebody is there again, the decision is shown again and the
    // run ends.
    let mut world = World::new(&[5], 0);
    let end = resume(&mut run, &module, &mut world, &AtomicBool::new(false));
    assert!(made(&end), "{end:?}");
    assert_eq!(world.calls, ["library.generate_part"]);
    Ok(())
}

#[test]
fn the_harness_s_policy_decides_when_the_person_gets_the_case() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    // Two attempts allowed instead of three: the same module hands the pin
    // table to the person, who says "again".
    let mut world = World::new(&[5], 2);
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(2),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    let asked: Vec<&str> = world.shown.iter().map(|(_, id)| id.as_str()).collect();
    assert_eq!(asked, ["pins/table", "package/generator"]);
    Ok(())
}

#[test]
fn the_plugin_s_own_rule_refuses_before_any_engine_call() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    // Four pins for five terminals: asked again, checked once.
    let mut world = World::new(&[4, 5], 0);
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(3),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    assert_eq!(world.model_values.len(), 2);
    assert_eq!(
        world
            .calls
            .iter()
            .filter(|c| *c == "library.pinout_preview")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn replies_of_one_group_may_come_in_any_order() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let page = |id: u32| Event::Reply {
        id,
        handle: format!("blob:page-{id}"),
        view: String::new(),
        cut: false,
        revision: None,
        refusal: None,
    };
    let began = begin(3);
    let first = Event::Start {
        inputs: text(&began.inputs)?,
        policies: began.policies,
        host: began.host,
        via: began.via,
    };
    let mut in_order = Run::new();
    let asked = in_order.deliver(&module, first.clone())?;
    assert!(matches!(
        asked.as_slice(),
        [Request::Call { .. }, Request::Call { .. }]
    ));
    assert!(in_order.deliver(&module, page(1))?.is_empty());
    let then = in_order.deliver(&module, page(2))?;
    let mut reversed = Run::new();
    reversed.deliver(&module, first)?;
    assert!(reversed.deliver(&module, page(2))?.is_empty());
    assert_eq!(reversed.deliver(&module, page(1))?, then);
    assert_eq!(reversed.state(), in_order.state());
    Ok(())
}

/// A plugin as a closure, for the rules of the wire.
struct Script<F: Fn(&str, &Event) -> Vec<Request>>(F);

impl<F: Fn(&str, &Event) -> Vec<Request>> Stepper for Script<F> {
    fn step(&self, state: &str, event: &Event) -> Result<Stepped, String> {
        Ok(Stepped {
            output: Output {
                // The state counts the steps, so no two are alike.
                state: (state.parse::<u32>().unwrap_or(0) + 1).to_string(),
                requests: (self.0)(state, event),
            },
            fuel: 0,
        })
    }
}

fn call(id: u32, entry: &str, params: Value, want: &[&str]) -> Request {
    Request::Call {
        id,
        entry: entry.into(),
        params: params.to_string(),
        want: want.iter().map(|w| (*w).to_owned()).collect(),
        dry_run: false,
    }
}

fn done() -> Request {
    Request::Done {
        outcome: Outcome::Made,
        summary: "Done.".into(),
        result: "{}".into(),
    }
}

fn first() -> Start {
    Start {
        inputs: json!({}),
        policies: "{}".into(),
        host: HostFacts {
            window: false,
            vision: false,
        },
        via: String::new(),
    }
}

fn failed(end: End) -> String {
    match end {
        End::Failed(why) => why,
        other => format!("not failed: {other:?}"),
    }
}

#[test]
fn a_plugin_that_breaks_a_rule_of_the_wire_ends_its_run_with_the_reason() {
    let run_with = |script: &dyn Fn(&str, &Event) -> Vec<Request>| {
        let mut world = World::new(&[5], 0);
        failed(start(
            &mut Run::new(),
            &Script(script),
            &mut world,
            first(),
            &AtomicBool::new(false),
        ))
    };
    // It asks for nothing and does not end.
    let idle = run_with(&|_, _| Vec::new());
    assert!(idle.contains("asked for nothing"), "{idle}");
    // Two open requests under one id.
    let twice = run_with(&|state, _| match state {
        "" => vec![
            call(1, "project.status", json!({}), &[]),
            call(2, "project.status", json!({}), &[]),
        ],
        _ => vec![call(2, "project.status", json!({}), &[])],
    });
    assert!(twice.contains("the id 2"), "{twice}");
    // It ends with a request open.
    let early = run_with(&|_, _| vec![call(1, "project.status", json!({}), &[]), done()]);
    assert!(early.contains("still open (1)"), "{early}");
    // It closes what is not open.
    let closed = run_with(&|_, _| vec![Request::Close { id: 7 }, done()]);
    assert!(closed.contains("closed 7"), "{closed}");
    // An output past a bound.
    let big = run_with(&|_, _| {
        vec![
            Request::Item {
                id: 1,
                layout: "pins".into(),
                data: "x".repeat(limits::TEXT_BYTES + 1),
                waits: Waits::No,
                place: "chat".into(),
            },
            done(),
        ]
    });
    assert!(big.contains("handle"), "{big}");
}

#[test]
fn the_same_answer_in_the_same_state_a_second_time_stops_the_run() {
    // A plugin that keeps no count and asks the same thing for ever.
    struct Forgetful;
    impl Stepper for Forgetful {
        fn step(&self, _state: &str, _event: &Event) -> Result<Stepped, String> {
            Ok(Stepped {
                output: Output {
                    state: "same".into(),
                    requests: vec![call(1, "project.status", json!({}), &["/revision"])],
                },
                fuel: 0,
            })
        }
    }
    let mut world = World::new(&[5], 0);
    let mut run = Run::new();
    let why = failed(start(
        &mut run,
        &Forgetful,
        &mut world,
        first(),
        &AtomicBool::new(false),
    ));
    assert!(why.contains("go round for ever"), "{why}");
    // The first answer and its repeat: two calls, not thousands.
    assert_eq!(world.calls.len(), 2);
}

#[test]
fn content_stays_with_the_host_and_parameters_name_it_by_handle() -> Fallible {
    struct Seen {
        world: World,
        params: Vec<Value>,
    }
    impl Host for Seen {
        fn call(&mut self, entry: &str, params: Value, dry_run: bool) -> Called {
            self.params.push(params.clone());
            if entry == "library.pinout_schema" {
                let rows: Vec<Value> = (0..2000)
                    .map(|n| json!({"number": n, "pitch": 0.5}))
                    .collect();
                return Called {
                    result: Ok(json!({"rows": rows, "format": 1})),
                    revision: None,
                };
            }
            self.world.call(entry, params, dry_run)
        }
        fn data(&mut self, file: &str) -> Result<Value, Refusal> {
            match file {
                "data/maps/type-codes.json" => Ok(json!({"I1/O/T": "bidirectional"})),
                _ => self.world.data(file),
            }
        }
        fn model(&mut self, _ask: &ModelAsk<'_>) -> ModelAnswered {
            // An answer far larger than an event carries.
            let pins: Vec<Value> = (0..3000)
                .map(|n| json!({"name": format!("IO{n}")}))
                .collect();
            ModelAnswered {
                answers: vec![json!({"pins": pins})],
                ..ModelAnswered::default()
            }
        }
        fn show(&mut self, shown: &Shown<'_>) {
            self.world.show(shown);
        }
        fn close(&mut self, id: u32) {
            self.world.close(id);
        }
        fn wait(&mut self, open: &[(u32, Open)]) -> Waited {
            self.world.wait(open)
        }
        fn checkpoint(&mut self, label: &str) -> Result<(), String> {
            self.world.checkpoint(label)
        }
        fn revision(&mut self) -> Option<u64> {
            None
        }
    }
    let record = Request::Record {
        decisions: vec![Decision {
            id: "pins/table".into(),
            kind: "pin.table".into(),
            question: "What are the pins?".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Open,
        }],
    };
    let script = Script(move |state: &str, event: &Event| match (state, event) {
        ("", _) => vec![call(
            1,
            "library.pinout_schema",
            json!({}),
            &["/rows", "/format"],
        )],
        // The reply was cut to fit; the whole of it is behind its handle.
        (
            "1",
            Event::Reply {
                handle, cut, view, ..
            },
        ) => {
            assert!(*cut && view.len() < limits::EVENT_BYTES);
            assert!(view.contains(r#""pitch":"0.5""#), "a decimal is text");
            vec![
                Request::Model {
                    id: 2,
                    prompt: "pin-table".into(),
                    values: "{}".into(),
                    context: vec![handle.clone()],
                    schema: "pin-table".into(),
                    tools: Vec::new(),
                    samples: 1,
                },
                record.clone(),
            ]
        }
        // The answer is too large for the event: its handle goes into the
        // next call's parameters, whole and by a pointer.
        (
            "2",
            Event::Model {
                answers, handles, ..
            },
        ) => {
            assert_eq!(answers, &[String::new()]);
            vec![
                call(
                    3,
                    "library.pinout_preview",
                    json!({"document": {"$ref": handles[0]},
                           "first": {"$ref": handles[0], "at": "/pins/0/name"}}),
                    &[],
                ),
                Request::Data {
                    id: 4,
                    file: LEDGER.into(),
                    want: vec!["/decisions/0/id".into()],
                },
                Request::Data {
                    id: 5,
                    file: "data/maps/type-codes.json".into(),
                    want: vec![String::new()],
                },
                Request::Data {
                    id: 6,
                    file: handles[0].clone(),
                    want: vec!["/pins/2999/name".into()],
                },
            ]
        }
        ("4", Event::Reply { view, .. }) => {
            assert_eq!(view, r#"{"/decisions/0/id":"pins/table"}"#);
            Vec::new()
        }
        ("5", Event::Reply { view, .. }) => {
            assert_eq!(view, r#"{"":{"I1/O/T":"bidirectional"}}"#);
            Vec::new()
        }
        ("6", Event::Reply { view, .. }) => {
            assert_eq!(view, r#"{"/pins/2999/name":"IO2999"}"#);
            vec![done()]
        }
        _ => Vec::new(),
    });
    let mut host = Seen {
        world: World::new(&[5], 0),
        params: Vec::new(),
    };
    let mut run = Run::new();
    let end = start(
        &mut run,
        &script,
        &mut host,
        first(),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    let preview = host.params.get(1).ok_or("no second call")?;
    assert_eq!(
        preview["document"]["pins"].as_array().map(Vec::len),
        Some(3000)
    );
    assert_eq!(preview["first"], "IO0");
    Ok(())
}

#[test]
fn the_plugin_hears_of_a_document_that_moved_under_it() -> Fallible {
    // The person edits between the run's two calls.
    struct Moving(World);
    impl Host for Moving {
        fn call(&mut self, entry: &str, params: Value, dry_run: bool) -> Called {
            let called = self.0.call(entry, params, dry_run);
            // The call left the document at 4; then another hand moved it.
            self.0.revision = Some(7);
            Called {
                revision: Some(4),
                ..called
            }
        }
        fn data(&mut self, file: &str) -> Result<Value, Refusal> {
            self.0.data(file)
        }
        fn model(&mut self, ask: &ModelAsk<'_>) -> ModelAnswered {
            self.0.model(ask)
        }
        fn show(&mut self, shown: &Shown<'_>) {
            self.0.show(shown);
        }
        fn close(&mut self, id: u32) {
            self.0.close(id);
        }
        fn wait(&mut self, open: &[(u32, Open)]) -> Waited {
            self.0.wait(open)
        }
        fn checkpoint(&mut self, label: &str) -> Result<(), String> {
            self.0.checkpoint(label)
        }
        fn revision(&mut self) -> Option<u64> {
            self.0.revision
        }
        fn touched(&mut self, revision: u64) -> Option<Vec<String>> {
            // Since the run's own call left it at 4.
            (revision == 4).then(|| vec!["/drafts/26".into(), "/drafts/27".into()])
        }
    }
    let script = Script(|state: &str, event: &Event| match (state, event) {
        ("", _) => vec![call(1, "project.status", json!({}), &[])],
        (_, Event::Changed { .. }) => Vec::new(),
        _ => vec![done()],
    });
    let mut host = Moving(World::new(&[5], 0));
    host.0.revision = Some(3);
    let mut run = Run::new();
    let end = start(
        &mut run,
        &script,
        &mut host,
        first(),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    let events: Vec<&Event> = run.rows().iter().map(|row| &row.event).collect();
    assert!(
        matches!(
            events.as_slice(),
            [
                Event::Start { .. },
                Event::Changed {
                    revision: 7,
                    more: false,
                    ..
                },
                Event::Reply {
                    revision: Some(4),
                    ..
                }
            ]
        ),
        "{events:?}"
    );
    // The plugin is told which objects, so it can mark what rests on them.
    assert!(
        matches!(events[1], Event::Changed { touched, .. } if touched == &["/drafts/26", "/drafts/27"])
    );
    Ok(())
}

#[test]
fn an_item_that_stays_open_gets_each_thing_the_person_does() -> Fallible {
    // The person picks two rows, then presses Continue.
    struct Person {
        world: World,
        did: Vec<Waited>,
        shown: Vec<(u32, String, Value)>,
        closed: Vec<u32>,
    }
    impl Host for Person {
        fn call(&mut self, entry: &str, params: Value, dry_run: bool) -> Called {
            self.world.call(entry, params, dry_run)
        }
        fn data(&mut self, file: &str) -> Result<Value, Refusal> {
            self.world.data(file)
        }
        fn model(&mut self, ask: &ModelAsk<'_>) -> ModelAnswered {
            self.world.model(ask)
        }
        fn show(&mut self, shown: &Shown<'_>) {
            if let Shown::Item {
                id, place, data, ..
            } = shown
            {
                self.shown.push((*id, (*place).to_owned(), (*data).clone()));
            }
        }
        fn close(&mut self, id: u32) {
            self.closed.push(id);
        }
        fn wait(&mut self, _open: &[(u32, Open)]) -> Waited {
            if self.did.is_empty() {
                Waited::Gone
            } else {
                self.did.remove(0)
            }
        }
        fn checkpoint(&mut self, label: &str) -> Result<(), String> {
            self.world.checkpoint(label)
        }
        fn revision(&mut self) -> Option<u64> {
            None
        }
    }
    let item = |picked: u32, place: &str| Request::Item {
        id: 1,
        layout: "pins".into(),
        data: json!({"picked": picked}).to_string(),
        waits: Waits::Open,
        place: place.into(),
    };
    let script = Script(move |state: &str, event: &Event| match (state, event) {
        ("", _) => vec![item(0, "chat")],
        // Each pick replaces the item's data; the second opens it larger.
        ("1", Event::Input { .. }) => vec![item(1, "chat")],
        ("2", Event::Input { .. }) => vec![item(2, "window")],
        (_, Event::Input { action, .. }) if action == "continue" => {
            vec![Request::Close { id: 1 }, done()]
        }
        _ => Vec::new(),
    });
    let pick = |row: &str| Waited::Did {
        id: 1,
        action: "pins".into(),
        values: json!({"chosen": {"pins": [row]}}),
    };
    let mut host = Person {
        world: World::new(&[5], 0),
        did: vec![
            pick("14"),
            pick("15"),
            Waited::Did {
                id: 1,
                action: "continue".into(),
                values: json!({}),
            },
        ],
        shown: Vec::new(),
        closed: Vec::new(),
    };
    let mut run = Run::new();
    let end = start(
        &mut run,
        &script,
        &mut host,
        first(),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    let places: Vec<(&str, &Value)> = host
        .shown
        .iter()
        .map(|(_, place, data)| (place.as_str(), &data["picked"]))
        .collect();
    assert_eq!(
        places,
        [
            ("chat", &json!(0)),
            ("chat", &json!(1)),
            ("window", &json!(2))
        ]
    );
    assert_eq!(host.closed, [1]);
    let inputs = run
        .rows()
        .iter()
        .filter(|row| matches!(row.event, Event::Input { .. }))
        .count();
    assert_eq!(inputs, 3);
    Ok(())
}

/// A module built on another version of the step wire cannot read an
/// event this host writes (as a module built before the model event's
/// `samples` cannot): the step fails with a named refusal that says which
/// module, its ABI and the field, never a bare decoding error.
#[test]
fn a_module_on_another_step_wire_is_refused_by_name_and_field() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let described = module.describe_harness().map_err(|f| f.to_string())?;
    // A model event with a field this module's wire does not have.
    let event = json!({"model": {"id": 1, "answers": [], "handles": [], "refusals": [],
        "usage": {"requests": 1, "input_tokens": 10, "output_tokens": 5}, "later": []}});
    let Err(failure) = module.step_text("", &event.to_string()) else {
        return Err("the module read a field it does not know".into());
    };
    let problem = failure.problems.first().ok_or("no problem")?;
    assert_eq!(problem.code, "plugin.step_wire", "{failure}");
    assert_eq!(problem.field.as_deref(), Some("later"));
    for named in [
        format!("The plugin {} version {}", described.id, described.version),
        format!("(ABI {})", described.abi),
        "cannot read the field `later` of an event".to_owned(),
        "rebuild it with this version's SDK".to_owned(),
    ] {
        assert!(
            problem.message.contains(&named),
            "{named}: {}",
            problem.message
        );
    }
    // The same event as the host writes it reads.
    let written = Event::Model {
        id: 1,
        answers: Vec::new(),
        handles: Vec::new(),
        refusals: Vec::new(),
        usage: Usage::default(),
        samples: vec![Usage::default()],
    };
    let text = serde_json::to_value(&written)?.to_string();
    if let Err(failure) = module.step_text("", &text) {
        assert!(
            failure
                .problems
                .iter()
                .all(|p| p.code != "plugin.step_wire"),
            "{failure}"
        );
    }
    Ok(())
}

/// A datasheet page with an ohm sign (U+2126) is not Unicode NFC, which the
/// step wire requires, and the live ESP32-S31 run failed writing the step
/// that carried that page's text. The host hands a plugin every text in
/// NFC: the ohm sign becomes the Greek capital omega it is equivalent to.
#[test]
fn an_event_s_text_reaches_the_plugin_in_nfc() -> Fallible {
    let page = "\u{2022} 50 \u{2126} impedance";
    let event = sparksmith_generator_abi::step::Event::Reply {
        id: 1,
        handle: "blob:1".into(),
        view: json!({"/text": page}).to_string(),
        cut: false,
        revision: None,
        refusal: None,
    };
    let made = run::nfc_event(event)?;
    let sparksmith_generator_abi::step::Event::Reply { view, .. } = &made else {
        return Err("not a reply".into());
    };
    assert!(
        view.contains('\u{03A9}') && !view.contains('\u{2126}'),
        "{view}"
    );
    // The step can now be written.
    sparksmith_generator_abi::step::invoke("", &made).map_err(|e| e.to_string())?;
    // A text already in NFC is left as it is.
    let plain = sparksmith_generator_abi::step::Event::Reply {
        id: 2,
        handle: "blob:2".into(),
        view: json!({"/text": "\u{03A9}"}).to_string(),
        cut: false,
        revision: None,
        refusal: None,
    };
    assert_eq!(run::nfc_event(plain.clone())?, plain);
    Ok(())
}

/// A host whose every call answers with `reply`, and that keeps nothing.
struct Answering {
    reply: Value,
    calls: usize,
}

impl Host for Answering {
    fn call(&mut self, _entry: &str, _params: Value, _dry_run: bool) -> Called {
        self.calls += 1;
        Called {
            result: Ok(self.reply.clone()),
            revision: None,
        }
    }
    fn data(&mut self, file: &str) -> Result<Value, Refusal> {
        Err(Refusal {
            code: "host.unavailable".into(),
            message: format!("No file {file}."),
        })
    }
    fn model(&mut self, _ask: &ModelAsk<'_>) -> ModelAnswered {
        ModelAnswered {
            answers: Vec::new(),
            refusals: Vec::new(),
            usage: Usage::default(),
            samples: Vec::new(),
            reasoning: super::drive::Reasoning::default(),
            ..ModelAnswered::default()
        }
    }
    fn show(&mut self, _shown: &Shown<'_>) {}
    fn close(&mut self, _id: u32) {}
    fn wait(&mut self, _open: &[(u32, Open)]) -> Waited {
        Waited::Gone
    }
    fn checkpoint(&mut self, _label: &str) -> Result<(), String> {
        Ok(())
    }
    fn revision(&mut self) -> Option<u64> {
        None
    }
}

/// A plugin that never ends: each step counts, so no state repeats, and
/// asks for one more call.
struct Endless;

impl Stepper for Endless {
    fn step(&self, state: &str, _event: &Event) -> Result<Stepped, String> {
        let n: u64 = state.parse().unwrap_or(0);
        Ok(Stepped {
            output: Output {
                state: (n + 1).to_string(),
                requests: vec![call(1, "project.status", json!({}), &[])],
            },
            fuel: 0,
        })
    }
}

/// A run that never ends is stopped at the step limit, failed, naming it
/// and where it is set; nothing panics and no step past it is taken. The
/// default holds a run whose limits were not set, and a limit the person
/// changed is the one held.
#[test]
fn a_run_past_the_step_limit_ends_failed_naming_it() {
    for limits in [
        None,
        Some(PluginLimits {
            steps: 150,
            content_mib: 64,
        }),
    ] {
        let mut host = Answering {
            reply: json!({}),
            calls: 0,
        };
        let mut run = Run::new();
        if let Some(limits) = limits {
            run.set_limits(limits);
        }
        let steps = limits.unwrap_or_default().steps;
        let why = failed(start(
            &mut run,
            &Endless,
            &mut host,
            first(),
            &AtomicBool::new(false),
        ));
        assert_eq!(
            why,
            format!(
                "The run took {steps} steps, the most this plugin may take, so it was stopped. The limit is set in Settings › Plugins."
            )
        );
        assert_eq!(run.steps(), steps);
    }
    assert_eq!(PluginLimits::default().steps, 10_000);
}

/// A run whose replies pile up past the content limit is stopped, failed,
/// naming the limit: what it keeps is never cut silently.
#[test]
fn a_run_past_the_content_limit_ends_failed_naming_it() {
    // A quarter of the limit a reply, and its JSON around it: the fourth
    // passes the limit.
    let limit = PluginLimits::default().content_bytes();
    let quarter = usize::try_from(limit / 4).unwrap_or(usize::MAX);
    let mut host = Answering {
        reply: json!({"text": "x".repeat(quarter)}),
        calls: 0,
    };
    let mut run = Run::new();
    let why = failed(start(
        &mut run,
        &Endless,
        &mut host,
        first(),
        &AtomicBool::new(false),
    ));
    assert!(
        why.starts_with("The run keeps 65 MiB of replies, answers and files")
            && why.ends_with(
                "more than the 64 MiB this plugin may keep, so it was stopped. The limit is set in Settings › Plugins."
            ),
        "{why}"
    );
    assert_eq!(host.calls, 4);
    assert!(run.blobs.bytes() > limit);

    // A limit the person lowered is the one held: 1 MiB, passed by the
    // first reply of 1.5 MiB.
    let mut host = Answering {
        reply: json!({"text": "x".repeat(3 * 512 * 1024)}),
        calls: 0,
    };
    let mut run = Run::new();
    run.set_limits(PluginLimits {
        steps: 10_000,
        content_mib: 1,
    });
    let why = failed(start(
        &mut run,
        &Endless,
        &mut host,
        first(),
        &AtomicBool::new(false),
    ));
    assert!(
        why.starts_with("The run keeps 2 MiB of replies, answers and files, more than the 1 MiB this plugin may keep"),
        "{why}"
    );
    assert_eq!(host.calls, 1);
}

/// A run started while the window asks a question (a recovery, a save)
/// waits: each call the window refuses as busy is made again once it is
/// free, the plugin never hears it was busy and spends no attempt, and the
/// run goes on by itself to its end.
#[test]
fn a_call_the_busy_window_refuses_waits_and_the_run_goes_on_by_itself() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let mut world = World::new(&[5], 0);
    world.busy = 3;
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(3),
        &AtomicBool::new(false),
    );
    assert!(made(&end), "{end:?}");
    // Three waits, all told what the window is busy with; one free.
    assert_eq!(world.window_waits.len(), 3);
    assert!(world.window_waits.iter().all(|w| w.contains("recover")));
    assert_eq!(world.window_freed, 1);
    // The first call was made four times; the plugin heard one reply.
    assert_eq!(
        world
            .calls
            .iter()
            .filter(|c| *c == "assist.document_text")
            .count(),
        5,
        "{:?}",
        world.calls
    );
    assert!(
        !run.rows().iter().any(|row| matches!(
            &row.event,
            Event::Reply { refusal: Some(r), .. } if r.code == "live.busy"
        )),
        "no step hears the window was busy"
    );
    Ok(())
}

/// Stop while a call waits for the window ends the run as Stop does.
#[test]
fn stop_while_a_call_waits_for_the_window_ends_the_run_cancelled() -> Fallible {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let module = runtime.load(&fixture()?).map_err(|f| f.to_string())?;
    let mut world = World::new(&[5], 0);
    world.busy = 1;
    world.stop_while_busy = true;
    let mut run = Run::new();
    let end = start(
        &mut run,
        &module,
        &mut world,
        begin(3),
        &AtomicBool::new(false),
    );
    let End::Ended(ended) = &end else {
        return Err(format!("{end:?}").into());
    };
    assert_eq!(ended.outcome, Outcome::Cancelled);
    assert_eq!(world.window_waits.len(), 1);
    assert_eq!(world.window_freed, 1);
    assert_eq!(run.rows().last().map(|r| &r.event), Some(&Event::Cancel));
    Ok(())
}
