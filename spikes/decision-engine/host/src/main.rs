//! Spike driver: runs the step module on the wasmi host as built
//! (`sparksmith_generators`, unchanged, its default limits) with a fake
//! model, a fake surface and a scripted person, and checks the claims of
//! `docs/design/decision-engine.md` §2: a loop with a refusing verifier, a
//! person's decision, cancel in the middle, resume from the saved state
//! alone, a byte-identical replay, and what each step costs.
//!
//! `decision-host-spike MODULE.wasm [OUT.json]`
use decision_step_spike::{
    Candidate, Event, PARAM_EVENT, PARAM_STATE, Phase, Policy, Request, STEP, State, StepOut,
};
use serde_json::{Value, json};
use sparksmith_generator_abi::{codec, v1};
use sparksmith_generators::{Limits, Loaded, WasmiRuntime};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

type Fallible<T> = Result<T, String>;

/// One step as the host saw it.
#[derive(Clone)]
struct Stepped {
    event: Vec<u8>,
    request_bytes: usize,
    /// The reply's body: the canonical `StepOut`.
    body: Vec<u8>,
    state: Vec<u8>,
    out: StepOut,
    fuel: u64,
    memory: usize,
    micros: u128,
}

fn canon<T: serde::Serialize>(value: &T) -> Fallible<Vec<u8>> {
    codec::encode(value).map_err(|e| e.to_string())
}

fn text(bytes: &[u8]) -> Fallible<String> {
    String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())
}

/// The ABI's own envelope, unchanged: the state and the event are two text
/// parameters of an `Invoke` for the capability `step`.
fn envelope(state: Option<&[u8]>, event: &[u8]) -> Fallible<Vec<u8>> {
    let mut params = v1::Params::new();
    params.insert(
        PARAM_STATE.into(),
        v1::ParamValue::Text(text(state.unwrap_or_default())?),
    );
    params.insert(PARAM_EVENT.into(), v1::ParamValue::Text(text(event)?));
    canon(&v1::Invoke {
        abi: v1::ABI,
        capability: STEP.into(),
        params,
        scope: None,
    })
}

/// One invoke of the module: a fresh instance, the host's fuel and memory
/// bounds, raw bytes in and out.
fn step_bytes(loaded: &Loaded<'_>, state: Option<&[u8]>, event: &[u8]) -> Fallible<Stepped> {
    let request = envelope(state, event)?;
    let started = Instant::now();
    let raw = loaded
        .generate_raw(&request)
        .map_err(|failure| failure.to_string())?;
    let micros = started.elapsed().as_micros();
    if raw.status != v1::STATUS_OK {
        return Err(format!("the module refused: {}", text(&raw.body)?));
    }
    let out: StepOut =
        codec::decode(&raw.body, v1::limits::RESPONSE_BYTES).map_err(|e| e.to_string())?;
    Ok(Stepped {
        event: event.to_vec(),
        request_bytes: request.len(),
        state: canon(&out.state)?,
        body: raw.body,
        out,
        fuel: raw.fuel_used,
        memory: raw.memory_bytes,
        micros,
    })
}

fn step(loaded: &Loaded<'_>, state: Option<&[u8]>, event: &Event) -> Fallible<Stepped> {
    step_bytes(loaded, state, &canon(event)?)
}

/// Everything outside the plugin: a model that answers by attempt, a
/// surface whose check refuses a set number of times, and a person who
/// answers from a script. All of it deterministic.
struct World {
    /// The pin count the model gives on each attempt (the last repeats).
    model_counts: Vec<u32>,
    check_refusals: u32,
    answers: BTreeMap<String, String>,
    calls: Vec<String>,
    model_requests: Vec<(String, u32, String)>,
    decisions_shown: Vec<String>,
    items: Vec<String>,
    done: Option<(String, String)>,
}

impl World {
    fn new(model_counts: &[u32], check_refusals: u32) -> Self {
        Self {
            model_counts: model_counts.to_vec(),
            check_refusals,
            answers: BTreeMap::from([
                ("generator".to_owned(), "tabbed".to_owned()),
                ("pin_table".to_owned(), "again".to_owned()),
            ]),
            calls: Vec::new(),
            model_requests: Vec::new(),
            decisions_shown: Vec::new(),
            items: Vec::new(),
            done: None,
        }
    }

    /// Carry out one request; the event it answers with, when it takes one.
    fn perform(&mut self, request: &Request) -> Option<Event> {
        match request {
            Request::Call { id, entry, params } => {
                self.calls.push(entry.clone());
                let reply = |ok: bool, handle: String, problems: Vec<String>| Event::Reply {
                    id: *id,
                    ok,
                    handle,
                    count: 0,
                    problems,
                };
                Some(match entry.as_str() {
                    "assist.document_text" => {
                        let page = params.get("pages").cloned().unwrap_or_default();
                        reply(true, format!("blob:page-{page}"), Vec::new())
                    }
                    "library.pinout_preview" if self.check_refusals > 0 => {
                        self.check_refusals -= 1;
                        reply(
                            false,
                            String::new(),
                            vec![
                                "Pin 4 has no function; a no-connect pin is of class device_nc."
                                    .to_owned(),
                            ],
                        )
                    }
                    "library.pinout_preview" => reply(true, "plan:1".to_owned(), Vec::new()),
                    _ => reply(true, "revision:2".to_owned(), Vec::new()),
                })
            }
            Request::Model {
                id,
                tier,
                attempt,
                note,
                ..
            } => {
                self.model_requests
                    .push((tier.clone(), *attempt, note.clone()));
                let n = self.model_requests.len();
                let count = self
                    .model_counts
                    .get(n - 1)
                    .or(self.model_counts.last())
                    .copied()
                    .unwrap_or(0);
                Some(Event::Reply {
                    id: *id,
                    ok: true,
                    handle: format!("blob:proposal-{n}"),
                    count,
                    problems: Vec::new(),
                })
            }
            Request::Decide { id, decision, .. } => {
                self.decisions_shown.push(decision.clone());
                Some(Event::Answer {
                    id: *id,
                    choice: self.answers.get(decision).cloned().unwrap_or_default(),
                })
            }
            Request::Item { text, .. } => {
                self.items.push(text.clone());
                None
            }
            Request::Done { outcome, summary } => {
                self.done = Some((outcome.clone(), summary.clone()));
                None
            }
        }
    }
}

fn start(max_attempts: u32, pad: usize) -> Event {
    Event::Start {
        part: "TLV75733PDBVR".into(),
        document: "tlv757p.pdf".into(),
        terminals: 5,
        pages: vec![3, 32],
        policy: Policy { max_attempts },
        candidates: vec![
            Candidate {
                value: "tabbed".into(),
                title: "Tabbed small-outline (SOT-23-5)".into(),
                evidence: "p.31: DBV0005A, 5 leads, 0.95 mm pitch".into(),
            },
            Candidate {
                value: "gull-wing".into(),
                title: "Gull-wing (SOIC, SOP)".into(),
                evidence: "p.31: gull-wing leads on two sides".into(),
            },
        ],
        pad: "x".repeat(pad),
    }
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

/// Drive a run from `state` (or from `first`) to its end, or to where the
/// drive says to stop. The steps taken, in order.
fn drive(
    loaded: &Loaded<'_>,
    world: &mut World,
    first: &Event,
    mut state: Option<Vec<u8>>,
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
        let stepped = step(loaded, state.as_deref(), &event)?;
        state = Some(stepped.state.clone());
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

    println!("module: {} bytes, loaded in {load_micros} µs", module.len());
    println!("A. the full run: the check refuses twice, the person chooses the generator");
    let mut world = World::new(&[5], 2);
    let full = drive(&loaded, &mut world, &start(3, 0), None, Drive::default())?;
    let end = last(&full)?;
    check(
        "ends made",
        world.done.as_ref().map(|d| d.0.as_str()) == Some("made"),
    )?;
    check("the phase is done", end.out.state.phase == Phase::Done)?;
    check("three model requests", world.model_requests.len() == 3)?;
    check(
        "the second and third carry the refusal",
        world.model_requests[1].2.contains("device_nc")
            && world.model_requests[2].2.contains("device_nc"),
    )?;
    check(
        "the retries go to the larger tier",
        world.model_requests[0].0 == "small" && world.model_requests[1].0 == "large",
    )?;
    check(
        "three checks, then one generate",
        world
            .calls
            .iter()
            .filter(|c| *c == "library.pinout_preview")
            .count()
            == 3
            && world
                .calls
                .iter()
                .filter(|c| *c == "library.generate_part")
                .count()
                == 1,
    )?;
    check(
        "the person was asked once, for the generator",
        world.decisions_shown == ["generator"],
    )?;
    check(
        "the ledger holds the pin table and the person's choice",
        end.out.state.decisions.len() == 2
            && end.out.state.decisions[1].by == "person"
            && end.out.state.decisions[1].answer == "tabbed",
    )?;

    println!("B. replay: the recorded events alone, no model, no surface");
    let mut state: Option<Vec<u8>> = None;
    let mut same_bytes = true;
    let mut same_fuel = true;
    for row in &full {
        let again = step_bytes(&loaded, state.as_deref(), &row.event)?;
        same_bytes &= again.body == row.body;
        same_fuel &= again.fuel == row.fuel;
        state = Some(again.state);
    }
    check("every step's reply is byte-identical", same_bytes)?;
    check("every step takes the same fuel", same_fuel)?;
    let other = WasmiRuntime::new(limits);
    let reloaded = other.load(&module).map_err(|f| f.to_string())?;
    let mut state: Option<Vec<u8>> = None;
    let mut same_elsewhere = true;
    for row in &full {
        let again = step_bytes(&reloaded, state.as_deref(), &row.event)?;
        same_elsewhere &= again.body == row.body && again.fuel == row.fuel;
        state = Some(again.state);
    }
    check("and in a second runtime", same_elsewhere)?;

    println!("C. cancel in the middle (Stop while the second check is out)");
    let at = full
        .iter()
        .enumerate()
        .filter(|(_, s)| s.out.state.phase == Phase::Checking)
        .nth(1)
        .map(|(i, _)| i + 2)
        .ok_or("no second check")?;
    let mut world = World::new(&[5], 2);
    let cancelled = drive(
        &loaded,
        &mut world,
        &start(3, 0),
        None,
        Drive {
            cancel_at: Some(at),
            ..Drive::default()
        },
    )?;
    let end = last(&cancelled)?;
    check(
        "ends cancelled",
        world.done.as_ref().map(|d| d.0.as_str()) == Some("cancelled"),
    )?;
    check("nothing is open", end.out.state.open.is_empty())?;
    check(
        "nothing was made",
        !world.calls.iter().any(|c| c == "library.generate_part"),
    )?;
    let late = step(
        &loaded,
        Some(&end.state),
        &Event::Reply {
            id: 99,
            ok: true,
            handle: "plan:late".into(),
            count: 0,
            problems: Vec::new(),
        },
    )?;
    check(
        "a late reply changes nothing",
        late.state == end.state && late.out.requests.is_empty(),
    )?;

    println!("D. resume: the host dies with a model request out; only the state is kept");
    let die = full
        .iter()
        .position(|s| s.out.state.phase == Phase::Proposing && s.out.state.attempt == 2)
        .map(|i| i + 1)
        .ok_or("no second proposal")?;
    let mut world = World::new(&[5], 2);
    let before = drive(
        &loaded,
        &mut world,
        &start(3, 0),
        None,
        Drive {
            die_after: Some(die),
            ..Drive::default()
        },
    )?;
    let dir = std::env::temp_dir().join(format!("decision-spike-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("state.json");
    std::fs::write(&file, &last(&before)?.state).map_err(|e| e.to_string())?;
    // A new process would start here: a new runtime, the module loaded
    // again, the state read from disk.
    let fresh = WasmiRuntime::new(limits);
    let again = fresh.load(&module).map_err(|f| f.to_string())?;
    let saved = std::fs::read(&file).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&dir);
    // The model request of the last step never reached the fake model: the
    // host died first. Resume has the plugin say it again.
    let after = drive(
        &again,
        &mut world,
        &Event::Resume,
        Some(saved),
        Drive::default(),
    )?;
    check(
        "resume says again what was open",
        matches!(
            after.first().map(|s| s.out.requests.as_slice()),
            Some([Request::Model { attempt: 2, .. }])
        ),
    )?;
    check(
        "resume leaves the state as it was",
        after.first().map(|s| &s.state) == before.last().map(|s| &s.state),
    )?;
    check(
        "the resumed run ends in the same state, byte for byte",
        last(&after)?.state == last(&full)?.state,
    )?;
    check(
        "and made the part once",
        world
            .calls
            .iter()
            .filter(|c| *c == "library.generate_part")
            .count()
            == 1,
    )?;

    println!("E. the parallel group answered in the other order");
    let mut world = World::new(&[5], 2);
    let swapped = drive(
        &loaded,
        &mut world,
        &start(3, 0),
        None,
        Drive {
            last_first: true,
            ..Drive::default()
        },
    )?;
    check(
        "the same final state, byte for byte",
        last(&swapped)?.state == last(&full)?.state,
    )?;

    println!("F. policy is data: two attempts allowed, so the person gets the case");
    let mut world = World::new(&[5], 2);
    let strict = drive(&loaded, &mut world, &start(2, 0), None, Drive::default())?;
    check(
        "the person is asked about the pin table, then the generator",
        world.decisions_shown == ["pin_table", "generator"],
    )?;
    check(
        "and it ends made",
        last(&strict)?.out.state.phase == Phase::Done,
    )?;
    check(
        "with the person's go-ahead in the ledger",
        last(&strict)?
            .out
            .state
            .decisions
            .iter()
            .any(|d| d.decision == "pin_table.retry" && d.by == "person"),
    )?;
    println!("G. the plugin's own rule refuses before any engine call");
    let mut world = World::new(&[4, 5], 0);
    let ruled = drive(&loaded, &mut world, &start(3, 0), None, Drive::default())?;
    check(
        "four pins for five terminals: asked again, checked once",
        world.model_requests.len() == 2
            && world.model_requests[1].2.contains("4 pins")
            && world
                .calls
                .iter()
                .filter(|c| *c == "library.pinout_preview")
                .count()
                == 1
            && last(&ruled)?.out.state.phase == Phase::Done,
    )?;

    println!("H. what a step costs (state carried in and out), median of 25 runs");
    let mut rows = Vec::new();
    for pad in [0usize, 1_000, 8_000, 24_000, 56_000] {
        let mut per_step: Vec<Vec<u128>> = Vec::new();
        let mut one = Vec::new();
        for _ in 0..25 {
            let mut world = World::new(&[5], 2);
            one = drive(&loaded, &mut world, &start(3, pad), None, Drive::default())?;
            per_step.push(one.iter().map(|s| s.micros).collect());
        }
        let steps = one.len();
        let micros: Vec<u128> = (0..steps)
            .map(|k| median(per_step.iter().map(|run| run[k]).collect()))
            .collect();
        let fuel: Vec<u64> = one.iter().map(|s| s.fuel).collect();
        let state_bytes = one.iter().map(|s| s.state.len()).max().unwrap_or(0);
        let request_bytes = one.iter().map(|s| s.request_bytes).max().unwrap_or(0);
        let memory = one.iter().map(|s| s.memory).max().unwrap_or(0);
        let row = json!({
            "pad_bytes": pad,
            "steps": steps,
            "state_bytes_max": state_bytes,
            "request_bytes_max": request_bytes,
            "fuel_per_step_min": fuel.iter().min(),
            "fuel_per_step_max": fuel.iter().max(),
            "fuel_run_total": fuel.iter().sum::<u64>(),
            "micros_per_step_median": median(micros.clone()),
            "micros_per_step_max": micros.iter().max(),
            "micros_run_total": micros.iter().sum::<u128>(),
            "memory_bytes_max": memory,
        });
        println!("  {row}");
        rows.push(row);
    }
    report.insert("cost".into(), Value::Array(rows));

    println!("I. where the bound bites: the state rides in a request of at most 64 KiB");
    let mut bound = Vec::new();
    for pad in [56_000usize, 60_000, 62_000, 64_000, 70_000] {
        let mut world = World::new(&[5], 2);
        let outcome = match drive(&loaded, &mut world, &start(3, pad), None, Drive::default()) {
            Ok(trace) => format!("ran, {} steps", trace.len()),
            Err(why) => why,
        };
        println!("  ballast {pad} bytes: {outcome}");
        bound.push(json!({"pad_bytes": pad, "outcome": outcome}));
    }
    let refused = step(&loaded, None, &start(3, 70_000))
        .err()
        .unwrap_or_default();
    check(
        "a 70 000-byte event is refused by the host, naming the limit",
        refused.contains("65536"),
    )?;
    report.insert("bound".into(), Value::Array(bound));

    println!("J. the host's checks as built");
    let described = loaded.describe_raw().map_err(|f| f.to_string())?;
    let description: v1::Description =
        codec::decode(&described, limits.description_bytes).map_err(|e| e.to_string())?;
    check(
        "the description is the ABI's, one capability `step` of effect none",
        description.capabilities.len() == 1
            && description.capabilities[0].name == STEP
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
                "event": serde_json::from_slice::<Value>(&s.event).unwrap_or(Value::Null),
                "phase": serde_json::to_value(s.out.state.phase).unwrap_or(Value::Null),
                "requests": s.out.requests.len(),
                "state_bytes": s.state.len(),
                "request_bytes": s.request_bytes,
                "fuel": s.fuel,
                "memory_bytes": s.memory,
                "micros": s.micros,
                "state_sha256": codec::hex(&codec::sha256(&s.state)),
            })
        })
        .collect();
    let final_state: State = last(&full)?.out.state.clone();
    report.insert("module_bytes".into(), json!(module.len()));
    report.insert(
        "module_sha256".into(),
        json!(codec::hex(&codec::sha256(&module))),
    );
    report.insert("load_micros".into(), json!(load_micros));
    report.insert(
        "limits".into(),
        json!({"fuel": limits.fuel, "memory_bytes": limits.memory_bytes,
        "request_bytes": limits.request_bytes, "response_bytes": limits.response_bytes}),
    );
    report.insert("full_run".into(), Value::Array(trace));
    report.insert(
        "final_state".into(),
        serde_json::to_value(&final_state).map_err(|e| e.to_string())?,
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
