//! Human-readable labels for automation commands, privacy tiers, durations,
//! and part-design publish summaries shown in the Assistant transcript.
//!
//! Raw tool IDs (e.g. `layout.place_part`) and raw JSON payloads remain
//! accessible behind `Details` disclosures; the main transcript rows stay calm
//! and scannable in plain engineering English.
use serde_json::Value;
use sparksmith_assist::model::AiPrivacyMode;

/// Structured user-facing label for a tool call row: a short action phrase
/// (`verb`, drawn in primary ink) plus an optional concise subject (`detail`,
/// drawn in muted ink, e.g. `"J1, U1"` or `"15 mm around U2"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLabel {
    pub verb: String,
    pub detail: Option<String>,
}

impl CommandLabel {
    /// Combined single-line string (`"Placed J1, U1"` or `"Autorouted board"`).
    pub fn plain(&self) -> String {
        match &self.detail {
            Some(detail) if !detail.is_empty() => format!("{} {detail}", self.verb),
            _ => self.verb.clone(),
        }
    }
}

/// Canonical display label for an [`AiPrivacyMode`].
pub const fn privacy_mode_label(mode: AiPrivacyMode) -> &'static str {
    match mode {
        AiPrivacyMode::EuSovereign => "EU Sovereign",
        AiPrivacyMode::EuHybrid => "EU Hybrid",
        AiPrivacyMode::Frontier => "Frontier",
    }
}

/// Canonical display label for a wire privacy mode slug (`"eu-sovereign"`,
/// `"eu-hybrid"`, `"frontier"`), never appending `"(Locked)"` to the text.
pub fn privacy_mode_label_from_wire(wire: &str) -> &str {
    match wire.trim() {
        "eu-sovereign" => "EU Sovereign",
        "eu-hybrid" => "EU Hybrid",
        "frontier" => "Frontier",
        other => other,
    }
}

/// Format a call duration concisely (`"0.4 s"`, `"12 s"`, `"1m 15s"`).
pub fn format_duration(secs: f32) -> String {
    if !secs.is_finite() || secs < 0.05 {
        return "<0.1 s".to_owned();
    }
    if secs < 10.0 {
        format!("{secs:.1} s")
    } else if secs < 90.0 {
        format!("{:.0} s", secs.round())
    } else {
        let total = secs.round() as u64;
        let mins = total / 60;
        let rem = total % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

/// Human-readable label for a single automation command ID (`domain.verb`).
///
/// When `running` is true, uses progressive tense (`"Autorouting board"`).
/// When `running` is false, uses completed past tense (`"Autorouted board"`).
pub fn command_label(entry: &str, running: bool) -> String {
    let trimmed = entry.trim();
    if let Some(file) = trimmed.strip_prefix("data ") {
        return if running {
            format!("Reading {file}")
        } else {
            format!("Read {file}")
        };
    }
    let mapped = match trimmed {
        // Layout & placement
        "layout.place_part" | "layout.place" | "component.place" | "component.place_board_only" => {
            Some(("Placing", "Placed"))
        }
        "layout.move_part" | "layout.move" => Some(("Moving", "Moved")),
        "layout.rotate_part" => Some(("Rotating", "Rotated")),
        "layout.placement_lock" | "layout.lock_objects" => {
            Some(("Locking anchors", "Locked anchors"))
        }
        "board.edit" => Some(("Updating board outline", "Updated board outline")),
        "layout.set_keepout" | "layout.add_keepout" => Some(("Setting keepout", "Set keepout")),
        "layout.add_via" => Some(("Adding via", "Added via")),
        "layout.add_track" | "layout.route_connect" => Some(("Routing trace", "Routed trace")),
        "layout.autoroute" => Some(("Autorouting board", "Autorouted board")),
        "layout.unroute" => Some(("Unrouting traces", "Unrouted traces")),
        "layout.tune_pairs" => Some(("Tuning differential pairs", "Tuned differential pairs")),
        "layout.fanout" => Some(("Creating fanout", "Created fanout")),
        "layout.route_report" => Some(("Checking routing report", "Checked routing report")),
        "layout.stackups" => Some(("Checking stackups", "Checked stackups")),
        "layout.use_stackup" => Some(("Applying stackup", "Applied stackup")),
        "layout.fill_zones" | "layout.refill" | "fill.add" | "fill.refill" => {
            Some(("Pouring copper planes", "Poured copper planes"))
        }
        // Floorplan
        "plan.area_add" => Some(("Adding floorplan area", "Added floorplan area")),
        "plan.area_edit" => Some(("Updating floorplan area", "Updated floorplan area")),
        "plan.corridor_add" => Some(("Adding routing corridor", "Added routing corridor")),
        "plan.corridor_edit" => Some(("Updating routing corridor", "Updated routing corridor")),
        "plan.edge_lock" => Some(("Locking board edge", "Locked board edge")),
        "plan.intent_set" => Some(("Setting floorplan intent", "Set floorplan intent")),
        "plan.power_set" => Some(("Configuring power tree", "Configured power tree")),
        "plan.notes" => Some(("Checking floorplan notes", "Checked floorplan notes")),
        "plan.propose" => Some(("Proposing floorplan", "Proposed floorplan")),
        "plan.decide" => Some(("Applying floorplan decision", "Applied floorplan decision")),
        "plan.sample_placements" => Some(("Comparing placements", "Compared placements")),
        "plan.place" | "plan.apply_option" => Some(("Applying placement", "Applied placement")),
        "plan.suggest" => Some(("Finding route repairs", "Found route repairs")),
        // Schematic
        "schematic.place_symbol" => Some(("Placing symbol", "Placed symbol")),
        "schematic.connect_net_label" => Some(("Connecting net label", "Connected net label")),
        "schematic.add_wire" => Some(("Wiring schematic", "Wired schematic")),
        "schematic.auto_layout" => Some(("Laying out schematic", "Laid out schematic")),
        "schematic.erc" => Some(("Running electrical checks", "Ran electrical checks")),
        "instance.set_properties" | "library.set_part_values" => {
            Some(("Setting part values", "Set part values"))
        }
        "script" => Some(("Running design script", "Ran design script")),
        "apply_candidate" => Some(("Applying specialist layout", "Applied specialist layout")),
        // Library & part design
        "library.draft_part" => Some(("Drafting part", "Drafted part")),
        "library.generate_part" => Some(("Generating part", "Generated part")),
        "library.generators" | "library.match_generators" => {
            Some(("Checking part generators", "Checked part generators"))
        }
        "library.search" => Some(("Searching library", "Searched library")),
        "library.sources" => Some(("Checking library folders", "Checked library folders")),
        "library.review_check" => Some(("Checking part review", "Checked part review")),
        "library.publish" => Some(("Publishing part", "Published part")),
        "library.body_fit" => Some(("Checking 3D body fit", "Checked 3D body fit")),
        "library.make_body" => Some(("Generating 3D body", "Generated 3D body")),
        "library.advisory" | "library.yanked" => {
            Some(("Checking part advisories", "Checked part advisories"))
        }
        "component.check" => Some(("Checking component", "Checked component")),
        "component.draft" => Some(("Drafting component", "Drafted component")),
        // Project, rules, fab, view, assist
        "project.bom" => Some(("Reading bill of materials", "Read bill of materials")),
        "project.inspect" => Some(("Inspecting project", "Inspected project")),
        "project.issues" => Some(("Checking design issues", "Checked design issues")),
        "project.rename" => Some(("Renaming project", "Renamed project")),
        "project.save" => Some(("Saving project", "Saved project")),
        "project.new" => Some(("Creating project", "Created project")),
        "project.export_fabrication" | "fabrication.generate" => Some((
            "Generating fabrication files",
            "Generated fabrication files",
        )),
        "fabrication.preflight" => Some(("Running fab preflight", "Ran fab preflight")),
        "fab.panel_suggest" => Some(("Checking panel layout", "Checked panel layout")),
        "rules.edit" => Some(("Updating design rules", "Updated design rules")),
        "rules.fab_profiles" => Some(("Checking fab profiles", "Checked fab profiles")),
        "rules.set_fab_profile" => Some(("Setting fab profile", "Set fab profile")),
        "view.context" => Some(("Checking active view", "Checked active view")),
        "view.open" => Some(("Switching view", "Switched view")),
        "view.render_snapshot" => Some(("Rendering board view", "Rendered board view")),
        "assist.ask" => Some(("Asking a question", "Asked a question")),
        "assist.review_report" => Some(("Preparing review report", "Prepared review report")),
        "assist.document_page" => Some(("Reading datasheet page", "Read datasheet page")),
        "assist.document_text" => Some(("Reading datasheet text", "Read datasheet text")),
        "assist.step_result" => Some(("Recording stage result", "Recorded stage result")),
        _ => None,
    };
    if let Some((prog, done)) = mapped {
        return if running { prog } else { done }.to_owned();
    }
    fallback_command_label(trimmed, running)
}

/// Clean fallback formatter for an unmapped `domain.verb` command ID:
/// `"layout.set_keepout"` -> `"Set keepout"`, `"sensor.calibrate"` -> `"Calibrate sensor"`.
pub fn fallback_command_label(entry: &str, running: bool) -> String {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return if running { "Working" } else { "Completed" }.to_owned();
    }
    let Some((domain, action)) = trimmed.split_once('.') else {
        return title_case_first(&trimmed.replace(['_', '-'], " "));
    };
    let domain_words = domain.replace(['_', '-'], " ");
    let parts: Vec<&str> = action.split(['_', '-']).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return title_case_first(&domain_words);
    }
    let first = parts[0];
    let rest = parts[1..].join(" ");
    let verb = inflect_verb(first, running);
    if rest.is_empty() {
        format!("{verb} {domain_words}")
    } else {
        format!("{verb} {rest}")
    }
}

fn inflect_verb(verb: &str, running: bool) -> String {
    let pair = match verb {
        "add" => Some(("Adding", "Added")),
        "apply" => Some(("Applying", "Applied")),
        "check" => Some(("Checking", "Checked")),
        "clear" => Some(("Clearing", "Cleared")),
        "connect" => Some(("Connecting", "Connected")),
        "create" => Some(("Creating", "Created")),
        "delete" | "remove" => Some(("Removing", "Removed")),
        "draft" => Some(("Drafting", "Drafted")),
        "edit" | "update" => Some(("Updating", "Updated")),
        "export" => Some(("Exporting", "Exported")),
        "find" | "search" => Some(("Searching", "Searched")),
        "generate" => Some(("Generating", "Generated")),
        "get" | "list" | "read" | "inspect" => Some(("Inspecting", "Inspected")),
        "import" => Some(("Importing", "Imported")),
        "lock" => Some(("Locking", "Locked")),
        "move" => Some(("Moving", "Moved")),
        "open" => Some(("Opening", "Opened")),
        "place" => Some(("Placing", "Placed")),
        "publish" => Some(("Publishing", "Published")),
        "rename" => Some(("Renaming", "Renamed")),
        "render" => Some(("Rendering", "Rendered")),
        "route" => Some(("Routing", "Routed")),
        "run" => Some(("Running", "Ran")),
        "save" => Some(("Saving", "Saved")),
        "set" => Some(("Setting", "Set")),
        "unlock" => Some(("Unlocking", "Unlocked")),
        "verify" => Some(("Verifying", "Verified")),
        _ => None,
    };
    if let Some((prog, done)) = pair {
        return if running { prog } else { done }.to_owned();
    }
    title_case_first(verb)
}

fn title_case_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Produce a human-readable [`CommandLabel`] for a transcript `CallRow`
/// (`row.line` such as `"apply layout.place_part"` or `"query view.context"`,
/// plus its pretty-printed JSON `row.input`).
pub fn call_row_label(line: &str, input_json: &str, running: bool) -> CommandLabel {
    let trimmed = line.trim();
    let (prefix_verb, entries_str) = match trimmed.split_once(' ') {
        Some((
            v @ ("apply" | "query" | "describe" | "search" | "workflow" | "spawn_agents"),
            rest,
        )) => (Some(v), rest.trim()),
        _ => (None, trimmed),
    };

    if prefix_verb == Some("describe") {
        let first = entries_str.split(',').next().unwrap_or(entries_str).trim();
        return CommandLabel {
            verb: if running { "Checking" } else { "Checked" }.to_owned(),
            detail: Some(command_subject(first)),
        };
    }

    if prefix_verb == Some("search") {
        return CommandLabel {
            verb: if running { "Searching" } else { "Searched" }.to_owned(),
            detail: (!entries_str.is_empty()).then(|| clip_detail(entries_str, 40)),
        };
    }

    if prefix_verb == Some("spawn_agents") || trimmed == "spawn_agents" {
        return CommandLabel {
            verb: if running {
                "Running parallel specialists"
            } else {
                "Ran parallel specialists"
            }
            .to_owned(),
            detail: None,
        };
    }

    let entries: Vec<&str> = entries_str
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let Some(&first) = entries.first() else {
        return CommandLabel {
            verb: fallback_command_label(trimmed, running),
            detail: None,
        };
    };

    let parsed_input = serde_json::from_str::<Value>(input_json).ok();
    let detail = extract_input_detail(first, parsed_input.as_ref());

    if entries.len() > 1 {
        // Check if every entry in a multi-op `apply` is the same command (e.g. placing 3 parts).
        let all_same = entries.iter().all(|e| *e == first);
        let base = command_label(first, running);
        if all_same {
            let detail = detail.or_else(|| Some(format!("×{}", entries.len())));
            return CommandLabel { verb: base, detail };
        }
        return CommandLabel {
            verb: base,
            detail: Some(format!("+{} more", entries.len() - 1)),
        };
    }

    let verb = command_label(first, running);
    // Avoid awkward "Placed" with no object when we have no detail; command_label
    // returns "Placed" for `layout.place_part` so we can attach "J1, U1" cleanly,
    // or fall back to "Placed part" when no refdes detail is present.
    let (verb, detail) = match (first, detail) {
        (
            "layout.place_part" | "layout.place" | "component.place" | "component.place_board_only",
            None,
        ) => (
            if running {
                "Placing part"
            } else {
                "Placed part"
            }
            .to_owned(),
            None,
        ),
        ("layout.move_part" | "layout.move", None) => (
            if running { "Moving part" } else { "Moved part" }.to_owned(),
            None,
        ),
        ("layout.rotate_part", None) => (
            if running {
                "Rotating part"
            } else {
                "Rotated part"
            }
            .to_owned(),
            None,
        ),
        (_, d) => (verb, d),
    };
    CommandLabel { verb, detail }
}

fn command_subject(entry: &str) -> String {
    let raw = entry.trim();
    if let Some((domain, action)) = raw.split_once('.') {
        format!(
            "{} {}",
            domain.replace(['_', '-'], " "),
            action.replace(['_', '-'], " ")
        )
    } else {
        raw.replace(['_', '-'], " ")
    }
}

fn extract_input_detail(entry: &str, input: Option<&Value>) -> Option<String> {
    let input = input?;
    // For `apply` calls, collect subjects across `operations`.
    if let Some(ops) = input["operations"].as_array() {
        let mut items: Vec<String> = Vec::new();
        for op in ops {
            let params = &op["params"];
            if let Some(s) = extract_param_subject(params)
                && !items.contains(&s)
            {
                items.push(s);
            }
        }
        if !items.is_empty() {
            return Some(format_short_list(&items, 3));
        }
    }
    let params = if input["params"].is_object() {
        &input["params"]
    } else {
        input
    };
    if entry == "view.open"
        && let Some(ws) = params["workspace"].as_str()
    {
        return Some(match params["view"].as_str() {
            Some(view) => format!("{ws} · {view}"),
            None => ws.to_owned(),
        });
    }
    if entry == "library.search"
        && let Some(q) = params["query"].as_str().or_else(|| params["text"].as_str())
    {
        return Some(clip_detail(q, 32));
    }
    extract_param_subject(params).map(|s| clip_detail(&s, 36))
}

fn extract_param_subject(params: &Value) -> Option<String> {
    for key in [
        "designator",
        "refdes",
        "reference",
        "name",
        "mpn",
        "net",
        "area",
        "label",
    ] {
        if let Some(s) = params[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    if let Some(arr) = params["refdes"]
        .as_array()
        .or_else(|| params["designators"].as_array())
    {
        let names: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(str::to_owned)
            .collect();
        if !names.is_empty() {
            return Some(format_short_list(&names, 3));
        }
    }
    None
}

fn format_short_list(items: &[String], max_shown: usize) -> String {
    if items.len() <= max_shown {
        items.join(", ")
    } else {
        format!(
            "{}, +{} more",
            items[..max_shown].join(", "),
            items.len() - max_shown
        )
    }
}

fn clip_detail(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// True when a call row is internal schema/context plumbing rather than a
/// substantive engineering step, so live headers prefer a reasoning heading.
pub fn is_plumbing_only_call(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("describe ")
        || trimmed == "describe"
        || trimmed == "query view.context"
        || trimmed == "view.context"
}

/// Synthesize a calm, engineering-outcome headline from the succeeded tool-call
/// lines (`RowState::Done`) inside a collapsed Work-Trace span (e.g.,
/// `"Placed 20 parts · Wired 14 nets"`, `"Set fab profile & stackup"`,
/// `"Inspected design"`). Returns `None` when `lines` is empty.
pub fn summarize_succeeded_outcomes(lines: &[&str]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut placed_parts = 0usize;
    let mut generated_parts = 0usize;
    let mut wired_nets = 0usize;
    let mut added_blocks = 0usize;
    let mut added_vias = 0usize;
    let mut routed_traces = 0usize;
    let mut moved_parts = 0usize;

    let mut set_fab_profile = false;
    let mut set_stackup = false;
    let mut updated_rules = false;
    let mut updated_board = false;
    let mut locked_anchors = false;
    let mut updated_floorplan = false;
    let mut applied_placement = false;
    let mut autorouted = false;
    let mut poured_planes = false;
    let mut tuned_pairs = false;
    let mut exported_fab = false;
    let mut published_part = false;
    let mut schematic_laid_out = false;
    let mut updated_properties = false;
    let mut saved_project = false;
    let mut created_project = false;
    let mut applied_candidate = false;
    let mut ran_specialists = false;
    let mut ran_script = false;

    let mut checked_rules = false;
    let mut searched_library = false;
    let mut captured_view = false;
    let mut read_datasheet = false;
    let mut recorded_stage = false;

    for raw in lines {
        let trimmed = raw.trim();
        let (prefix, rest) = match trimmed.split_once(' ') {
            Some((
                v @ ("apply" | "act" | "query" | "show" | "describe" | "search" | "find"
                | "workflow"),
                r,
            )) => (Some(v), r.trim()),
            _ => (None, trimmed),
        };
        if matches!(prefix, Some("search" | "find")) {
            searched_library = true;
            continue;
        }
        if prefix == Some("describe") {
            continue;
        }
        if trimmed == "script" || trimmed.starts_with("script ") {
            ran_script = true;
            continue;
        }
        if trimmed == "spawn_agents" || trimmed.starts_with("spawn_agents ") {
            ran_specialists = true;
            continue;
        }
        if trimmed == "apply_candidate" || trimmed.starts_with("apply_candidate ") {
            applied_candidate = true;
            continue;
        }
        for op in rest.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match op {
                "component.place"
                | "component.place_board_only"
                | "layout.place"
                | "layout.place_part"
                | "schematic.place_symbol" => placed_parts += 1,
                "library.generate_part" | "library.draft_part" | "component.draft" => {
                    generated_parts += 1;
                }
                "schematic.connect_net_label" | "schematic.add_wire" => wired_nets += 1,
                "schematic.auto_layout" => schematic_laid_out = true,
                "block.instantiate_from_library" | "block.instance_schematic" | "block.add" => {
                    added_blocks += 1;
                }
                "rules.set_fab_profile" => set_fab_profile = true,
                "layout.use_stackup" => set_stackup = true,
                "rules.edit" | "net_class.edit" | "diff_pair.add" => updated_rules = true,
                "board.edit" => updated_board = true,
                "layout.lock_objects" | "layout.placement_lock" | "plan.edge_lock" => {
                    locked_anchors = true;
                }
                "plan.area_add" | "plan.area_edit" | "plan.corridor_add" | "plan.corridor_edit"
                | "plan.power_set" | "plan.intent_set" | "plan.propose" | "plan.decide" => {
                    updated_floorplan = true
                }
                "plan.apply_option" | "plan.place" => applied_placement = true,
                "layout.autoroute" => autorouted = true,
                "fill.add" | "fill.refill" | "layout.fill_zones" | "layout.refill" => {
                    poured_planes = true;
                }
                "layout.add_via" => added_vias += 1,
                "layout.add_track" | "layout.route_connect" => routed_traces += 1,
                "layout.move" | "layout.move_part" | "layout.rotate_part" => moved_parts += 1,
                "layout.tune_pairs" => tuned_pairs = true,
                "project.export_fabrication" | "fabrication.generate" => exported_fab = true,
                "library.publish" => published_part = true,
                "instance.set_properties"
                | "library.set_part_values"
                | "instance.set_companion"
                | "instance.set_text_placement"
                | "layout.text_add" => updated_properties = true,
                "project.save" => saved_project = true,
                "project.new" => created_project = true,
                "project.issues"
                | "schematic.erc"
                | "layout.route_report"
                | "plan.notes"
                | "fabrication.preflight"
                | "library.review_check"
                | "component.check"
                | "library.body_fit" => checked_rules = true,
                "library.search"
                | "library.generators"
                | "library.match_generators"
                | "library.sources" => searched_library = true,
                "view.render_snapshot" => captured_view = true,
                "assist.document_page" | "assist.document_text" => read_datasheet = true,
                "assist.step_result" => recorded_stage = true,
                _ => {}
            }
        }
    }

    let mut outcomes: Vec<String> = Vec::new();
    let noun = |n: usize, singular: &str, plural: &str| {
        if n == 1 {
            format!("{n} {singular}")
        } else {
            format!("{n} {plural}")
        }
    };
    if placed_parts > 0 {
        outcomes.push(format!("Placed {}", noun(placed_parts, "part", "parts")));
    }
    if wired_nets > 0 {
        outcomes.push(format!("Wired {}", noun(wired_nets, "net", "nets")));
    }
    if generated_parts > 0 {
        outcomes.push(format!(
            "Generated {}",
            noun(generated_parts, "part", "parts")
        ));
    }
    if set_fab_profile && set_stackup {
        outcomes.push("Set fab profile & stackup".to_owned());
    } else if set_fab_profile {
        outcomes.push("Set fab profile".to_owned());
    } else if set_stackup {
        outcomes.push("Applied stackup".to_owned());
    }
    if updated_board {
        outcomes.push("Updated board outline".to_owned());
    }
    if locked_anchors && updated_floorplan {
        outcomes.push("Locked anchors & planned floorplan".to_owned());
    } else if updated_floorplan {
        outcomes.push("Planned floorplan".to_owned());
    } else if locked_anchors {
        outcomes.push("Locked anchors".to_owned());
    }
    if applied_placement {
        outcomes.push("Applied placement".to_owned());
    }
    if autorouted {
        outcomes.push("Autorouted board".to_owned());
    }
    if poured_planes {
        outcomes.push("Poured copper planes".to_owned());
    }
    if added_vias > 0 {
        outcomes.push(format!("Added {}", noun(added_vias, "via", "vias")));
    }
    if routed_traces > 0 {
        outcomes.push(format!("Routed {}", noun(routed_traces, "trace", "traces")));
    }
    if moved_parts > 0 && placed_parts == 0 {
        outcomes.push(format!("Moved {}", noun(moved_parts, "part", "parts")));
    }
    if tuned_pairs {
        outcomes.push("Tuned differential pairs".to_owned());
    }
    if exported_fab {
        outcomes.push("Generated fabrication files".to_owned());
    }
    if published_part {
        outcomes.push("Published part".to_owned());
    }
    if applied_candidate {
        outcomes.push("Applied specialist layout".to_owned());
    }
    if added_blocks > 0 && placed_parts == 0 {
        outcomes.push(format!("Added {}", noun(added_blocks, "block", "blocks")));
    }
    if schematic_laid_out && wired_nets == 0 && placed_parts == 0 {
        outcomes.push("Laid out schematic".to_owned());
    }
    if updated_rules && !set_fab_profile && !set_stackup {
        outcomes.push("Updated design rules".to_owned());
    }
    if outcomes.is_empty() {
        if updated_properties {
            outcomes.push("Updated part properties".to_owned());
        } else if saved_project {
            outcomes.push("Saved project".to_owned());
        } else if created_project {
            outcomes.push("Created project".to_owned());
        } else if ran_specialists {
            outcomes.push("Ran parallel specialists".to_owned());
        } else if ran_script {
            outcomes.push("Ran design script".to_owned());
        }
    }

    if !outcomes.is_empty() {
        outcomes.truncate(3);
        return Some(outcomes.join(" · "));
    }

    let read_only = if captured_view {
        "Captured board view"
    } else if read_datasheet {
        "Read datasheet"
    } else if checked_rules && searched_library {
        "Checked library & rules"
    } else if checked_rules {
        "Checked design & rules"
    } else if searched_library {
        "Searched library"
    } else if recorded_stage {
        "Recorded stage summary"
    } else {
        "Inspected design"
    };
    Some(read_only.to_owned())
}

/// Convert a raw part-design publish check note (`"publishable: 6 new revisions: package 25 at revision 2; ..."`)
/// into `(concise_summary, revision_details)` so the card stays human-readable while
/// keeping full revision details accessible behind `Details`.
pub fn summarize_publish_note(quote: &str) -> Option<(String, String)> {
    let rest = quote.trim().strip_prefix("publishable:")?.trim();
    let (count_str, details) = rest
        .split_once("new revisions:")
        .or_else(|| rest.split_once("new revision:"))?;
    let count: usize = count_str.trim().parse().ok()?;
    let noun = if count == 1 {
        "new component revision"
    } else {
        "new component revisions"
    };
    Some((
        format!("Ready to publish {count} {noun}"),
        details.trim().to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_commands_for_running_and_done_states() {
        assert_eq!(command_label("library.draft_part", false), "Drafted part");
        assert_eq!(command_label("library.draft_part", true), "Drafting part");
        assert_eq!(command_label("component.check", false), "Checked component");
        assert_eq!(command_label("layout.autoroute", false), "Autorouted board");
        assert_eq!(command_label("layout.set_keepout", false), "Set keepout");
        assert_eq!(command_label("project.rename", false), "Renamed project");
    }

    #[test]
    fn fallback_formats_unknown_domain_verb_cleanly() {
        assert_eq!(
            fallback_command_label("thermal.check", false),
            "Checked thermal"
        );
        assert_eq!(
            fallback_command_label("thermal.add_heatsink", false),
            "Added heatsink"
        );
        assert_eq!(
            fallback_command_label("sensor.calibrate", false),
            "Calibrate sensor"
        );
    }

    #[test]
    fn extracts_refdes_details_for_placement_calls() {
        let input = r#"{"operations":[{"op":"layout.place_part","params":{"designator":"J1"}},{"op":"layout.place_part","params":{"designator":"U1"}}]}"#;
        let lbl = call_row_label("apply layout.place_part, layout.place_part", input, false);
        assert_eq!(lbl.verb, "Placed");
        assert_eq!(lbl.detail.as_deref(), Some("J1, U1"));
        assert_eq!(lbl.plain(), "Placed J1, U1");
    }

    #[test]
    fn canonical_privacy_labels_never_include_legacy_names() {
        assert_eq!(
            privacy_mode_label(AiPrivacyMode::EuSovereign),
            "EU Sovereign"
        );
        assert_eq!(privacy_mode_label(AiPrivacyMode::EuHybrid), "EU Hybrid");
        assert_eq!(privacy_mode_label(AiPrivacyMode::Frontier), "Frontier");
        assert_eq!(privacy_mode_label_from_wire("eu-sovereign"), "EU Sovereign");
        assert_eq!(privacy_mode_label_from_wire("eu-hybrid"), "EU Hybrid");
        assert_eq!(privacy_mode_label_from_wire("frontier"), "Frontier");
    }

    #[test]
    fn summarizes_verbose_publish_note_preserving_details() -> Result<(), &'static str> {
        let raw =
            "publishable: 6 new revisions: package 25 at revision 2; footprint 26 at revision 2";
        let (summary, details) = summarize_publish_note(raw).ok_or("parse publish note")?;
        assert_eq!(summary, "Ready to publish 6 new component revisions");
        assert_eq!(
            details,
            "package 25 at revision 2; footprint 26 at revision 2"
        );
        Ok(())
    }

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(0.01), "<0.1 s");
        assert_eq!(format_duration(0.42), "0.4 s");
        assert_eq!(format_duration(12.4), "12 s");
        assert_eq!(format_duration(125.0), "2m 5s");
    }

    #[test]
    fn synthesizes_engineering_outcomes_from_succeeded_calls() {
        assert_eq!(
            summarize_succeeded_outcomes(&[
                "describe component.place",
                "apply component.place, component.place, component.place",
                "apply schematic.connect_net_label, schematic.connect_net_label",
            ])
            .as_deref(),
            Some("Placed 3 parts · Wired 2 nets")
        );
        assert_eq!(
            summarize_succeeded_outcomes(&[
                "query rules.fab_profiles",
                "apply rules.set_fab_profile, layout.use_stackup",
            ])
            .as_deref(),
            Some("Set fab profile & stackup")
        );
        assert_eq!(
            summarize_succeeded_outcomes(&["query project.inspect", "describe board.edit"])
                .as_deref(),
            Some("Inspected design")
        );
        assert_eq!(
            summarize_succeeded_outcomes(&["query library.search", "query project.issues"])
                .as_deref(),
            Some("Checked library & rules")
        );
        assert!(is_plumbing_only_call("describe component.place"));
        assert!(is_plumbing_only_call("query view.context"));
        assert!(!is_plumbing_only_call("apply component.place"));
    }
}
