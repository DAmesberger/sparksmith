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
        "layout.place_part" | "component.place" => Some(("Placing", "Placed")),
        "layout.move_part" | "layout.move" => Some(("Moving", "Moved")),
        "layout.rotate_part" => Some(("Rotating", "Rotated")),
        "layout.placement_lock" => Some(("Locking anchors", "Locked anchors")),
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
        "layout.fill_zones" | "layout.refill" => {
            Some(("Refilling copper zones", "Refilled copper zones"))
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
        "schematic.erc" => Some(("Running electrical checks", "Ran electrical checks")),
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
        ("layout.place_part" | "component.place", None) => (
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
}
