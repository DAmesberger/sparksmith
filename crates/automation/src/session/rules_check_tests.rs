//! P3 and P4 verifiers on original synthetic pinouts: defaults the preview
//! refuses, an always-on warning, made positive and negative cases through
//! `library.explain_rules`, and the over-blocking sweep with an exact
//! count; and the sweep timed on the example board's ESP32 module.
use super::*;
use serde_json::json;
use sparksmith_core::Engine;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn call(session: &mut Session, command: &str, params: Value) -> Value {
    session.dispatch(json!({"command": command, "params": params}))
}

/// Three pins: `a` may be UART1's TX, `b` and `c` SPI1's SCK and MOSI,
/// each defaulting to `gpio` unless `defaults` says otherwise; `rules` as
/// given.
fn bridge(defaults: [&str; 3], rules: Value) -> Value {
    let pin =
        |row: &str, number: &str, default: &str, label: &str, peripheral: &str, role: &str| {
            json!({"row": row, "number": {"QFN-3": number}, "name": row.to_uppercase(),
            "class": "electrical", "default": default,
            "functions": [
                {"label": "gpio", "direction": "input", "signal": "digital"},
                {"label": label, "direction": "output", "signal": "digital",
                 "drive": "push_pull", "peripheral": peripheral, "role": role}
            ]})
        };
    json!({
        "format": 1,
        "device": {"name": "Original bridge", "reference": {"title": "Original bridge sheet"}},
        "variants": [{"name": "QFN-3", "terminal_count": 3}],
        "peripherals": [
            {"label": "UART1", "kind": "uart", "roles": [{"label": "TX"}]},
            {"label": "SPI1", "kind": "spi", "roles": [{"label": "SCK"}, {"label": "MOSI"}]}
        ],
        "pins": [
            pin("a", "1", defaults[0], "uart_tx", "UART1", "TX"),
            pin("b", "2", defaults[1], "spi_sck", "SPI1", "SCK"),
            pin("c", "3", defaults[2], "spi_mosi", "SPI1", "MOSI"),
        ],
        "rules": rules,
    })
}

const NO_UART_WITH_SPI: &str =
    r#"if used("UART1") && used("SPI1") { forbid("UART1 and SPI1 share a clock") } else { ok() }"#;

fn preview(session: &mut Session, document: Value) -> Value {
    call(
        session,
        "assist.pinout_preview",
        json!({"target": {"target": "new", "name": "Bridge"}, "document": document}),
    )
}

/// P3: a default that is none of the row's functions, and defaults that
/// together break a rule, are both told by the preview; no entry needed.
#[test]
fn the_preview_refuses_a_default_that_is_no_function_and_defaults_that_break_a_rule() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let unknown = preview(&mut session, bridge(["uart", "gpio", "gpio"], json!([])));
    assert!(
        unknown.to_string().contains("function.design_default"),
        "{unknown}"
    );
    let rules = json!([{"label": "no_uart_with_spi", "script": NO_UART_WITH_SPI}]);
    let clash = preview(
        &mut session,
        bridge(["uart_tx", "spi_sck", "gpio"], rules.clone()),
    );
    assert!(
        clash.to_string().contains("rule.default_conflict"),
        "{clash}"
    );
    let fine = preview(&mut session, bridge(["uart_tx", "gpio", "gpio"], rules));
    let text = fine.to_string();
    assert!(
        !text.contains("rule.default_conflict") && !text.contains("function.design_default"),
        "{fine}"
    );
    Ok(())
}

/// P4: a warning that always fires is told by the preview's rule checks:
/// its verdict with nothing selected is the warning.
#[test]
fn an_always_on_warning_shows_in_the_preview_rule_checks() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let rules = json!([
        {"label": "always", "script": r#"warn("check the strapping pins")"#},
        {"label": "no_uart_with_spi", "script": NO_UART_WITH_SPI}
    ]);
    let reply = preview(&mut session, bridge(["gpio", "gpio", "gpio"], rules));
    let checks = reply["result"]["rules"]
        .as_array()
        .ok_or(format!("{reply}"))?;
    let default = |label: &str| {
        checks
            .iter()
            .find(|c| c["label"] == label)
            .and_then(|c| c["default"].as_str())
            .map(str::to_owned)
    };
    let always = default("always").ok_or(format!("{reply}"))?;
    assert!(always.starts_with("warn"), "{always}");
    assert_eq!(
        default("no_uart_with_spi").as_deref(),
        Some("ok"),
        "{reply}"
    );
    Ok(())
}

fn verdict(reply: &Value, label: &str) -> Fallible<Value> {
    reply["result"]["rules"]
        .as_array()
        .ok_or(format!("{reply}"))?
        .iter()
        .find(|r| r["label"] == label)
        .map(|r| r["verdict"].clone())
        .ok_or_else(|| format!("no rule {label}: {reply}").into())
}

/// P4: the rule's own verdict on a made positive and a made negative case.
#[test]
fn explain_rules_gives_each_rule_its_verdict_on_a_made_case() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let rules = json!([{"label": "no_uart_with_spi", "script": NO_UART_WITH_SPI}]);
    let document = bridge(["gpio", "gpio", "gpio"], rules);
    let positive = call(
        &mut session,
        "library.explain_rules",
        json!({"document": document, "select": [
            {"pin": "a", "function": "uart_tx"}, {"pin": "b", "function": "spi_sck"}]}),
    );
    let forbid = verdict(&positive, "no_uart_with_spi")?;
    assert_eq!(forbid["verdict"], "forbid", "{positive}");
    assert_eq!(
        forbid["message"], "UART1 and SPI1 share a clock",
        "{positive}"
    );
    assert!(
        !positive["result"]["conflicts"]
            .as_array()
            .ok_or("conflicts")?
            .is_empty(),
        "{positive}"
    );
    let negative = call(
        &mut session,
        "library.explain_rules",
        json!({"document": document, "select": [{"pin": "b", "function": "spi_sck"}]}),
    );
    assert_eq!(
        verdict(&negative, "no_uart_with_spi")?["verdict"],
        "ok",
        "{negative}"
    );
    let unknown = call(
        &mut session,
        "library.explain_rules",
        json!({"document": document, "select": [{"pin": "a", "function": "spi_sck"}]}),
    );
    assert_eq!(unknown["ok"], false, "{unknown}");
    Ok(())
}

/// P4: the sweep charges a rule with exactly the pairs it blocks, and
/// names that it cites no source.
#[test]
fn the_sweep_lists_the_pairs_an_unsourced_rule_blocks() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let rules = json!([
        {"label": "no_uart_with_spi", "script": NO_UART_WITH_SPI},
        {"label": "fine", "script": "ok()", "source": {"page": 3, "table": "Table 2"}}
    ]);
    let reply = call(
        &mut session,
        "library.rule_sweep",
        json!({"document": bridge(["gpio", "gpio", "gpio"], rules)}),
    );
    let result = &reply["result"];
    // Three functions besides the defaults, each alone free; three pairs,
    // of which a.uart_tx with b.spi_sck and with c.spi_mosi are blocked.
    assert_eq!(result["functions"], 3, "{reply}");
    assert_eq!(result["pairs_total"], 3, "{reply}");
    assert_eq!(result["pairs_swept"], 3, "{reply}");
    assert_eq!(result["complete"], true, "{reply}");
    let rule = &result["rules"][0];
    assert_eq!(rule["label"], "no_uart_with_spi");
    assert_eq!(rule["sourced"], false);
    assert_eq!(rule["alone"], 0);
    assert_eq!(rule["pairs"], 2, "{reply}");
    assert_eq!(
        rule["listed"],
        json!(["A.uart_tx + B.spi_sck", "A.uart_tx + C.spi_mosi"]),
        "{reply}"
    );
    assert_eq!(result["rules"][1]["pairs"], 0);
    assert_eq!(result["rules"][1]["sourced"], true);
    let words = result["words"].to_string();
    assert!(
        words.contains("Rule ‘no_uart_with_spi’ forbids 0 functions alone and 2 pairs")
            && words.contains("cites no source"),
        "{words}"
    );
    Ok(())
}

/// The sweep on the example board's ESP32 module (54 pins with a choice,
/// 268 functions besides the defaults, 8 rules): its pair count and time.
/// Run with `cargo test --release -p sparksmith-automation
/// sweep_benchmark -- --ignored --nocapture`.
#[test]
#[ignore = "release-mode benchmark"]
fn sweep_benchmark() -> Fallible {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    let component = engine
        .project()
        .library
        .components
        .iter()
        .map(|p| &p.definition)
        .find(|c| !c.pin_rules.is_empty())
        .ok_or("a component with pin rules")?
        .clone();
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..3 {
        let started = std::time::Instant::now();
        let sweep = component.sweep_rules()?;
        times.push(started.elapsed());
        last = Some(sweep);
    }
    times.sort();
    let sweep = last.ok_or("a sweep")?;
    eprintln!(
        "sweep_benchmark: {} functions, {} of {} pairs, {} declaration conflicts, {} operations, complete {}: median {:?} (min {:?}, max {:?})",
        sweep.functions,
        sweep.pairs_swept,
        sweep.pairs_total,
        sweep.declaration_conflicts,
        sweep.operations,
        sweep.complete,
        times[1],
        times[0],
        times[2]
    );
    for line in &sweep.words {
        eprintln!("  {line}");
    }
    Ok(())
}
