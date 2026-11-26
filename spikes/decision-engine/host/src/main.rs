//! Spike driver: runs the step module on the wasmi host as built
//! (`sparksmith_generators`, unchanged, its default limits) on the
//! contract's wire (`sparksmith_generator_abi::step`), with a fake model, a
//! fake surface and a scripted person, and checks the claims of
//! `docs/design/decision-engine.md` §2: a loop with a refusing verifier, a
//! person's decision, cancel in the middle, resume from the saved state
//! alone, a byte-identical replay, and what each step costs.
//!
//! `decision-host-spike MODULE.wasm [OUT.json]`
use decision_step_spike::{Choice, Inputs, KIND_PIN_TABLE};
use serde_json::{Value, json};
use sparksmith_generator_abi::step::{
    self as wire, Decision, Event, Host, Outcome, Output, Refusal, Request, Usage,
};
use sparksmith_generator_abi::{codec, v1};
use sparksmith_generators::{Limits, Loaded, WasmiRuntime};
use std::collections::VecDeque;
use std::time::Instant;

type Fallible<T> = Result<T, String>;

/// One step as the host saw it.
#[derive(Clone)]
struct Stepped {
    event: Event,
    request_bytes: usize,
    /// The reply's body: the canonical `Output`.
    body: Vec<u8>,
    out: Output,
    fuel: u64,
    memory: usize,
    micros: u128,
}

fn text<T: serde::Serialize>(value: &T) -> Fallible<String> {
    let bytes = codec::encode(value).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// One invoke of the module: a fresh instance, the host's fuel and memory
/// bounds, the ABI's own envelope in and the contract's output back, held
/// to the contract's bounds.
fn step(loaded: &Loaded<'_>, state: &str, event: &Event) -> Fallible<Stepped> {
    let invoke = wire::invoke(state, event).map_err(|e| e.to_string())?;
    let request = codec::encode(&invoke).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let raw = loaded
        .generate_raw(&request)
        .map_err(|failure| failure.to_string())?;
    let micros = started.elapsed().as_micros();
    if raw.status != v1::STATUS_OK {
        return Err(format!(
            "the module refused: {}",
            String::from_utf8_lossy(&raw.body)
        ));
    }
    let out: Output =
        codec::decode(&raw.body, v1::limits::RESPONSE_BYTES).map_err(|e| e.to_string())?;
    out.check().map_err(|p| p.message)?;
    Ok(Stepped {
        event: event.clone(),
        request_bytes: request.len(),
        body: raw.body,
        out,
        fuel: raw.fuel_used,
        memory: raw.memory_bytes,
        micros,
    })
}

/// Everything outside the plugin: a model that answers by request, a
/// surface whose check refuses a set number of times, a person who answers
/// from a script, and the host's own ledger and undo labels. All of it
/// deterministic.
struct World {
    /// The pin count the model gives on each request (the last repeats).
    model_counts: Vec<u32>,
    check_refusals: u32,
    calls: Vec<String>,
    /// The values each model request carried.
    model_requests: Vec<String>,
    decisions_shown: Vec<String>,
    ledger: Vec<Decision>,
    labels: Vec<String>,
    done: Option<(Outcome, String)>,
}

impl World {
    fn new(model_counts: &[u32], check_refusals: u32) -> Self {
        Self {
            model_counts: model_counts.to_vec(),
            check_refusals,
            calls: Vec::new(),
            model_requests: Vec::new(),
            decisions_shown: Vec::new(),
            ledger: Vec::new(),
            labels: Vec::new(),
            done: None,
        }
    }

    /// Carry out one request; the event it answers with, when it takes one.
    fn perform(&mut self, request: &Request) -> Option<Event> {
        let reply = |id: u32, handle: &str, view: &str, refusal: Option<Refusal>| Event::Reply {
            id,
            handle: handle.to_owned(),
            view: view.to_owned(),
            cut: false,
            revision: None,
            refusal,
        };
        match request {
            Request::Call {
                id, entry, params, ..
            } => {
                self.calls.push(entry.clone());
                Some(match entry.as_str() {
                    "assist.document_text" => {
                        let page = serde_json::from_str::<Value>(params)
                            .ok()
                            .and_then(|v| v["pages"].as_str().map(str::to_owned))
                            .unwrap_or_default();
                        reply(*id, &format!("blob:page-{page}"), "", None)
                    }
                    "library.pinout_preview" if self.check_refusals > 0 => {
                        self.check_refusals -= 1;
                        reply(
                            *id,
                            "",
                            "",
                            Some(Refusal {
                                code: "pinout.blocking".into(),
                                message:
                                    "Pin 4 has no function; a no-connect pin is of class device_nc."
                                        .into(),
                            }),
                        )
                    }
                    "library.pinout_preview" => reply(*id, "plan:1", r#"{"/findings":[]}"#, None),
                    _ => reply(*id, "revision:2", "", None),
                })
            }
            Request::Model { id, values, .. } => {
                self.model_requests.push(values.clone());
                let n = self.model_requests.len();
                let count = self
                    .model_counts
                    .get(n - 1)
                    .or(self.model_counts.last())
                    .copied()
                    .unwrap_or(0);
                Some(Event::Model {
                    id: *id,
                    answers: vec![format!("{{\"count\":{count}}}")],
                    handles: vec![format!("blob:proposal-{n}")],
                    refusals: Vec::new(),
                    usage: Usage {
                        requests: 1,
                        input_tokens: 9_000,
                        output_tokens: 400,
                    },
                })
            }
            Request::Decide { id, decision, .. } => {
                self.decisions_shown.push(decision.id.clone());
                let choice = if decision.kind == KIND_PIN_TABLE {
                    "again"
                } else {
                    "tabbed"
                };
                Some(Event::Answer {
                    id: *id,
                    action: "choose".into(),
                    values: format!("{{\"value\":\"{choice}\"}}"),
                })
            }
            Request::Record { decisions } => {
                for decision in decisions {
                    self.ledger.retain(|d| d.id != decision.id);
                    self.ledger.push(decision.clone());
                }
                None
            }
            Request::Checkpoint { label } => {
                self.labels.push(label.clone());
                None
            }
            Request::Done {
                outcome, summary, ..
            } => {
                self.done = Some((*outcome, summary.clone()));
                None
            }
            Request::Item { .. } | Request::Listen { .. } | Request::Close { .. } => None,
            // The toy asks for neither.
            Request::Data { id, .. } | Request::Sub { id, .. } => Some(reply(
                *id,
                "",
                "",
                Some(Refusal {
                    code: "host.unavailable".into(),
                    message: "This driver has no such thing.".into(),
                }),
            )),
        }
    }
}

fn start(max_attempts: u32, pad: usize) -> Fallible<Event> {
    let inputs = Inputs {
        part: "TLV75733PDBVR".into(),
        document: "tlv757p.pdf".into(),
        terminals: 5,
        pages: vec![3, 32],
        candidates: vec![
            Choice {
                value: "tabbed".into(),
                title: "Tabbed small-outline (SOT-23-5)".into(),
                page: 31,
                quote: "DBV0005A, 5 leads, 0.95 mm pitch".into(),
            },
            Choice {
                value: "gull-wing".into(),
                title: "Gull-wing (SOIC, SOP)".into(),
                page: 31,
                quote: "gull-wing leads on two sides".into(),
            },
        ],
        pad: "x".repeat(pad),
    };
    // The harness's policies as the module gets them: canonical text. The
    // toy reads one number of them.
    let policies =
        json!({"decisions": {KIND_PIN_TABLE: {"attempts": max_attempts}}, "format": 1}).to_string();
    Ok(Event::Start {
        inputs: text(&inputs)?,
        policies,
        host: Host {
            window: true,
            vision: true,
        },
        via: String::new(),
    })
}

/// How a run is driven.
#[derive(Default, Clone, Copy)]
struct Drive {
    /// Answer a parallel group's requests last first.
    last_first: bool,
    /// Send Stop in place of the event that would be step `n` (from 1).
    cancel_at: Option<usize>,
    /// Stop driving after this many steps, as a host that died.
    die_after: Option<usize>,
}

/// Drive a run from `state` with `first` to its end, or to where the drive
/// says to stop. The steps taken, in order.
fn drive(
    loaded: &Loaded<'_>,
    world: &mut World,
    first: &Event,
    mut state: String,
    how: Drive,
) -> Fallible<Vec<Stepped>> {
    let mut trace = Vec::new();
    let mut pending: VecDeque<Request> = VecDeque::new();
    let mut next = Some(first.clone());
    loop {
        let event = match next.take() {
            Some(event) => event,
            None => {
                let request = if how.last_first {
                    pending.pop_back()
                } else {
                    pending.pop_front()
                };
                let Some(request) = request else { break };
                match world.perform(&request) {
                    Some(event) => event,
                    None => continue,
                }
            }
        };
        let event = if how.cancel_at == Some(trace.len() + 1) {
            // Stop: what was open is given up, its replies never delivered.
            pending.clear();
            Event::Cancel
        } else {
            event
        };
        let stepped = step(loaded, &state, &event)?;
        state.clone_from(&stepped.out.state);
        pending.extend(stepped.out.requests.iter().cloned());
        trace.push(stepped);
        if how.die_after == Some(trace.len()) {
            break;
        }
    }
    Ok(trace)
}

fn last(trace: &[Stepped]) -> Fallible<&Stepped> {
    trace.last().ok_or_else(|| "an empty run".to_owned())
}

fn phase(stepped: &Stepped) -> String {
    serde_json::from_str::<Value>(&stepped.out.state)
        .ok()
        .and_then(|v| v["phase"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn attempt(stepped: &Stepped) -> u64 {
    serde_json::from_str::<Value>(&stepped.out.state)
        .ok()
        .and_then(|v| v["attempt"].as_u64())
        .unwrap_or(0)
}

fn check(what: &str, ok: bool) -> Fallible<()> {
    if ok {
        println!("  ok    {what}");
        Ok(())
    } else {
        Err(format!("FAILED: {what}"))
    }
}

fn median(mut values: Vec<u128>) -> u128 {
    values.sort_unstable();
    values.get(values.len() / 2).copied().unwrap_or(0)
}

fn run(module_path: &str, out_path: Option<&str>) -> Fallible<()> {
    let module = std::fs::read(module_path).map_err(|e| format!("{module_path}: {e}"))?;
    // The host exactly as generators run under it: no limit changed.
    let limits = Limits::DEFAULT;
    let runtime = WasmiRuntime::new(limits);
    let loading = Instant::now();
    let loaded = runtime.load(&module).map_err(|f| f.to_string())?;
    let load_micros = loading.elapsed().as_micros();
    let mut report = serde_json::Map::new();
    let made = |world: &World| {
        world
            .calls
            .iter()
            .filter(|c| *c == "library.generate_part")
            .count()
    };
    let checks = |world: &World| {
        world
            .calls
            .iter()
            .filter(|c| *c == "library.pinout_preview")
            .count()
    };

    println!("module: {} bytes, loaded in {load_micros} µs", module.len());
    println!("A. the full run: the check refuses twice, the person chooses the generator");
    let mut world = World::new(&[5], 2);
    let full = drive(
        &loaded,
        &mut world,
        &start(3, 0)?,
        String::new(),
        Drive::default(),
    )?;
    let end = last(&full)?;
    check(
        "ends made",
        world.done.as_ref().map(|d| d.0) == Some(Outcome::Made),
    )?;
    check("the phase is done", phase(end) == "done")?;
    check("three model requests", world.model_requests.len() == 3)?;
    check(
        "the second and third carry the refusal",
        world.model_requests[1].contains("device_nc")
            && world.model_requests[2].contains("device_nc"),
    )?;
    check(
        "three checks, then one generate",
        checks(&world) == 3 && made(&world) == 1,
    )?;
    check(
        "the person was asked once, for the generator",
        world.decisions_shown == ["package/generator"],
    )?;
    check(
        "the host's ledger holds the pin table, twice verified, and the person's choice",
        world.ledger.len() == 2
            && world.ledger[0].id == "pins/table"
            && world.ledger[0]
                .answer
                .as_ref()
                .is_some_and(|a| a.by == "model" && a.verified.len() == 2)
            && world.ledger[1]
                .answer
                .as_ref()
                .is_some_and(|a| a.by == "person" && a.value == "tabbed"),
    )?;
    check(
        "the state holds no decision, and one undo step was named",
        !end.out.state.contains("Chosen on the card") && world.labels.len() == 1,
    )?;

    println!("B. replay: the recorded events alone, no model, no surface");
    let mut state = String::new();
    let mut same_bytes = true;
    let mut same_fuel = true;
    for row in &full {
        let again = step(&loaded, &state, &row.event)?;
        same_bytes &= again.body == row.body;
        same_fuel &= again.fuel == row.fuel;
        state = again.out.state;
    }
    check("every step's reply is byte-identical", same_bytes)?;
    check("every step takes the same fuel", same_fuel)?;
    let other = WasmiRuntime::new(limits);
    let reloaded = other.load(&module).map_err(|f| f.to_string())?;
    let mut state = String::new();
    let mut same_elsewhere = true;
    for row in &full {
        let again = step(&reloaded, &state, &row.event)?;
        same_elsewhere &= again.body == row.body && again.fuel == row.fuel;
        state = again.out.state;
    }
    check("and in a second runtime", same_elsewhere)?;

    println!("C. cancel in the middle (Stop while the second check is out)");
    let at = full
        .iter()
        .enumerate()
        .filter(|(_, s)| phase(s) == "checking")
        .nth(1)
        .map(|(i, _)| i + 2)
        .ok_or("no second check")?;
    let mut world = World::new(&[5], 2);
    let cancelled = drive(
        &loaded,
        &mut world,
        &start(3, 0)?,
        String::new(),
        Drive {
            cancel_at: Some(at),
            ..Drive::default()
        },
    )?;
    let end = last(&cancelled)?;
    check(
        "ends cancelled",
        world.done.as_ref().map(|d| d.0) == Some(Outcome::Cancelled),
    )?;
    check("nothing is open", end.out.state.contains("\"open\":[]"))?;
    check("nothing was made", made(&world) == 0)?;
    let late = step(
        &loaded,
        &end.out.state,
        &Event::Reply {
            id: 99,
            handle: "plan:late".into(),
            view: String::new(),
            cut: false,
            revision: None,
            refusal: None,
        },
    )?;
    check(
        "a late reply changes nothing",
        late.out.state == end.out.state && late.out.requests.is_empty(),
    )?;

    println!("D. resume: the host dies with a model request out; only the state is kept");
    let die = full
        .iter()
        .position(|s| phase(s) == "proposing" && attempt(s) == 2)
        .map(|i| i + 1)
        .ok_or("no second proposal")?;
    let mut world = World::new(&[5], 2);
    let before = drive(
        &loaded,
        &mut world,
        &start(3, 0)?,
        String::new(),
        Drive {
            die_after: Some(die),
            ..Drive::default()
        },
    )?;
    let dir = std::env::temp_dir().join(format!("decision-spike-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("state.json");
    std::fs::write(&file, &last(&before)?.out.state).map_err(|e| e.to_string())?;
    // A new process would start here: a new runtime, the module loaded
    // again, the state read from disk.
    let fresh = WasmiRuntime::new(limits);
    let again = fresh.load(&module).map_err(|f| f.to_string())?;
    let saved = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&dir);
    // The model request of the last step never reached the fake model: the
    // host died first. Resume has the plugin say it again.
    let after = drive(&again, &mut world, &Event::Resume, saved, Drive::default())?;
    check(
        "resume says again what was open",
        matches!(
            after.first().map(|s| s.out.requests.as_slice()),
            Some([Request::Model { .. }])
        ),
    )?;
    check(
        "resume leaves the state as it was",
        after.first().map(|s| &s.out.state) == before.last().map(|s| &s.out.state),
    )?;
    check(
        "the resumed run ends in the same state, byte for byte",
        last(&after)?.out.state == last(&full)?.out.state,
    )?;
    check("and made the part once", made(&world) == 1)?;

    println!("E. the parallel group answered in the other order");
    let mut world = World::new(&[5], 2);
    let swapped = drive(
        &loaded,
        &mut world,
        &start(3, 0)?,
        String::new(),
        Drive {
            last_first: true,
            ..Drive::default()
        },
    )?;
    check(
        "the same final state, byte for byte",
        last(&swapped)?.out.state == last(&full)?.out.state,
    )?;

    println!("F. policy is data: the harness allows two attempts, so the person gets the case");
    let mut world = World::new(&[5], 2);
    let strict = drive(
        &loaded,
        &mut world,
        &start(2, 0)?,
        String::new(),
        Drive::default(),
    )?;
    check(
        "the person is asked about the pin table, then the generator",
        world.decisions_shown == ["pins/table", "package/generator"],
    )?;
    check("and it ends made", phase(last(&strict)?) == "done")?;
    check(
        "with the person's go-ahead in the ledger",
        world.ledger.iter().any(|d| {
            d.id == "pins/table/retry" && d.answer.as_ref().is_some_and(|a| a.by == "person")
        }),
    )?;

    println!("G. the plugin's own rule refuses before any engine call");
    let mut world = World::new(&[4, 5], 0);
    let ruled = drive(
        &loaded,
        &mut world,
        &start(3, 0)?,
        String::new(),
        Drive::default(),
    )?;
    check(
        "four pins for five terminals: asked again, checked once",
        world.model_requests.len() == 2
            && world.model_requests[1].contains("4 pins")
            && checks(&world) == 1
            && phase(last(&ruled)?) == "done",
    )?;

    println!("H. what a step costs (state carried in and out), median of 25 runs");
    let mut rows = Vec::new();
    for pad in [0usize, 1_000, 8_000, 16_000, 22_000] {
        let mut per_step: Vec<Vec<u128>> = Vec::new();
        let mut one = Vec::new();
        for _ in 0..25 {
            let mut world = World::new(&[5], 2);
            one = drive(
                &loaded,
                &mut world,
                &start(3, pad)?,
                String::new(),
                Drive::default(),
            )?;
            per_step.push(one.iter().map(|s| s.micros).collect());
        }
        let steps = one.len();
        let micros: Vec<u128> = (0..steps)
            .map(|k| median(per_step.iter().map(|run| run[k]).collect()))
            .collect();
        let fuel: Vec<u64> = one.iter().map(|s| s.fuel).collect();
        let row = json!({
            "pad_bytes": pad,
            "steps": steps,
            "state_bytes_max": one.iter().map(|s| s.out.state.len()).max(),
            "request_bytes_max": one.iter().map(|s| s.request_bytes).max(),
            "fuel_per_step_min": fuel.iter().min(),
            "fuel_per_step_max": fuel.iter().max(),
            "fuel_run_total": fuel.iter().sum::<u64>(),
            "micros_per_step_median": median(micros.clone()),
            "micros_per_step_max": micros.iter().max(),
            "micros_run_total": micros.iter().sum::<u128>(),
            "memory_bytes_max": one.iter().map(|s| s.memory).max(),
        });
        println!("  {row}");
        rows.push(row);
    }
    report.insert("cost".into(), Value::Array(rows));

    println!(
        "I. where the contract's bounds bite: state at most {} bytes, event at most {}",
        wire::limits::STATE_BYTES,
        wire::limits::EVENT_BYTES
    );
    let mut bound = Vec::new();
    for pad in [22_000usize, 23_000, 24_000, 30_000] {
        let mut world = World::new(&[5], 2);
        let outcome = match drive(
            &loaded,
            &mut world,
            &start(3, pad)?,
            String::new(),
            Drive::default(),
        ) {
            Ok(trace) => format!("ran, {} steps", trace.len()),
            Err(why) => why,
        };
        println!("  ballast {pad} bytes: {outcome}");
        bound.push(json!({"pad_bytes": pad, "outcome": outcome}));
    }
    let refused = step(&loaded, "", &start(3, 30_000)?)
        .err()
        .unwrap_or_default();
    check(
        "a start event past the bound is refused, in words",
        !refused.is_empty(),
    )?;
    report.insert("bound".into(), Value::Array(bound));

    println!("J. the host's checks as built");
    let described = loaded.describe_raw().map_err(|f| f.to_string())?;
    let description: v1::Description =
        codec::decode(&described, limits.description_bytes).map_err(|e| e.to_string())?;
    check(
        "the description is the ABI's, one capability `step` of effect none",
        description.capabilities.len() == 1
            && description.capabilities[0].name == wire::STEP
            && description.capabilities[0].effect == v1::Effect::None,
    )?;
    let refusal = loaded
        .describe()
        .err()
        .map(|f| f.to_string())
        .unwrap_or_default();
    println!("  describe() today: {refusal}");
    check(
        "the description check still asks for generate-part",
        refusal.contains("generate-part"),
    )?;

    let trace: Vec<Value> = full
        .iter()
        .enumerate()
        .map(|(k, s)| {
            json!({
                "step": k + 1,
                "event": serde_json::to_value(&s.event).unwrap_or(Value::Null),
                "phase": phase(s),
                "requests": s.out.requests.len(),
                "state_bytes": s.out.state.len(),
                "request_bytes": s.request_bytes,
                "fuel": s.fuel,
                "memory_bytes": s.memory,
                "micros": s.micros,
                "state_sha256": codec::hex(&codec::sha256(s.out.state.as_bytes())),
            })
        })
        .collect();
    report.insert("module_bytes".into(), json!(module.len()));
    report.insert(
        "module_sha256".into(),
        json!(codec::hex(&codec::sha256(&module))),
    );
    report.insert("load_micros".into(), json!(load_micros));
    report.insert(
        "limits".into(),
        json!({"fuel": limits.fuel, "memory_bytes": limits.memory_bytes,
        "request_bytes": limits.request_bytes, "response_bytes": limits.response_bytes,
        "state_bytes": wire::limits::STATE_BYTES, "event_bytes": wire::limits::EVENT_BYTES}),
    );
    report.insert("full_run".into(), Value::Array(trace));
    report.insert(
        "final_state".into(),
        serde_json::from_str(&last(&full)?.out.state).map_err(|e| e.to_string())?,
    );
    if let Some(path) = out_path {
        let text =
            serde_json::to_string_pretty(&Value::Object(report)).map_err(|e| e.to_string())?;
        std::fs::write(path, text + "\n").map_err(|e| format!("{path}: {e}"))?;
        println!("measurements written to {path}");
    }
    println!("all checks passed");
    Ok(())
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(module) = args.first() else {
        eprintln!("usage: decision-host-spike MODULE.wasm [OUT.json]");
        return std::process::ExitCode::FAILURE;
    };
    match run(module, args.get(1).map(String::as_str)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            std::process::ExitCode::FAILURE
        }
    }
}
