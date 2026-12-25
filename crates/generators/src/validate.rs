//! Structural checks of a module's output before anyone uses it: every key
//! unique, every reference resolving, every value in range, the parts the
//! scope requires present and the others absent. The library's publish
//! rules then apply as to any authored part (slice GP1).
use sparksmith_generator_abi::Failure;
use sparksmith_generator_abi::v1::{
    self as v1, Description, Effect, Footprint, GENERATE_PART, Generation, Graphic, HoleShape,
    Model, Opening, PadKind, PadShape, ParamType, ParamValue, Point, Primitive, Scope, Symbol,
    Window, limits,
};
use std::collections::BTreeSet;

fn invalid(message: String) -> Failure {
    Failure::one(
        "generator.invalid_output",
        format!("{message} Nothing was changed."),
    )
}

fn text(what: &str, s: &str) -> Result<(), Failure> {
    if s.chars().count() > limits::TEXT_CHARS {
        return Err(invalid(format!(
            "The generator returned a {what} longer than {} characters.",
            limits::TEXT_CHARS
        )));
    }
    Ok(())
}

fn key(what: &str, s: &str) -> Result<(), Failure> {
    if s.is_empty() {
        return Err(invalid(format!(
            "The generator returned an empty {what} key."
        )));
    }
    text(what, s)
}

fn unique<'a>(
    what: &str,
    keys: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>, Failure> {
    let mut seen = BTreeSet::new();
    for k in keys {
        key(what, k)?;
        if !seen.insert(k) {
            return Err(invalid(format!(
                "The generator returned {what} \"{k}\" twice."
            )));
        }
    }
    Ok(seen)
}

fn count(what: &str, n: usize, max: usize) -> Result<(), Failure> {
    if n > max {
        return Err(invalid(format!(
            "The generator returned {n} {what}, more than the {max} allowed."
        )));
    }
    Ok(())
}

/// A length as a person reads it.
fn mm(nm: i64) -> f64 {
    nm as f64 / 1e6
}

fn coordinate(v: i64) -> Result<(), Failure> {
    if v.checked_abs().is_none_or(|a| a > limits::COORDINATE_NM) {
        return Err(invalid(format!(
            "The generator returned a coordinate of {} mm, beyond the 1 m bound.",
            mm(v)
        )));
    }
    Ok(())
}

fn point(p: &Point) -> Result<(), Failure> {
    coordinate(p[0])?;
    coordinate(p[1])
}

fn positive(what: &str, v: i64) -> Result<(), Failure> {
    if v <= 0 || v > limits::COORDINATE_NM {
        return Err(invalid(format!(
            "The generator returned a {what} of {} mm; it must be positive and at most 1 m.",
            mm(v)
        )));
    }
    Ok(())
}

fn graphic(g: &Graphic) -> Result<(), Failure> {
    if g.stroke_nm < 0 || g.stroke_nm > limits::COORDINATE_NM {
        return Err(invalid(format!(
            "The generator returned a stroke of {} mm.",
            mm(g.stroke_nm)
        )));
    }
    match &g.shape {
        Primitive::Line { a, b } | Primitive::Rect { min: a, max: b } => {
            point(a)?;
            point(b)
        }
        Primitive::Polyline { points } | Primitive::Polygon { points } => {
            count("points in one shape", points.len(), limits::POINTS)?;
            points.iter().try_for_each(point)
        }
        Primitive::Circle { center, radius_nm } => {
            point(center)?;
            positive("circle radius", *radius_nm)
        }
        Primitive::Arc {
            center, start, end, ..
        } => {
            point(center)?;
            point(start)?;
            point(end)?;
            // Squared distances in i128: coordinates are within 1 m, so
            // nothing overflows.
            let squared = |p: &[i64; 2]| {
                let dx = i128::from(p[0]) - i128::from(center[0]);
                let dy = i128::from(p[1]) - i128::from(center[1]);
                dx * dx + dy * dy
            };
            let (a, b) = (squared(start), squared(end));
            if a == 0 {
                return Err(invalid(
                    "The generator returned an arc that starts at its centre.".into(),
                ));
            }
            // |ra - rb| <= t  <=>  |a - b| <= t (ra + rb), and
            // ra + rb <= 2 * max(ra, rb) + 1 with integer square roots.
            let tolerance = i128::from(limits::ARC_RADIUS_NM);
            let reach = 2 * a.max(b).isqrt() + 2;
            if (a - b).abs() > tolerance * reach {
                return Err(invalid(
                    "The generator returned an arc whose ends are not on one circle about its centre.".into(),
                ));
            }
            Ok(())
        }
        Primitive::Text {
            at,
            height_nm,
            content,
            ..
        } => {
            point(at)?;
            positive("text height", *height_nm)?;
            if let sparksmith_generator_abi::v1::TextContent::Literal(s) = content {
                text("text", s)?;
            }
            Ok(())
        }
    }
}

fn graphics(what: &str, list: &[Graphic]) -> Result<(), Failure> {
    count(what, list.len(), limits::GRAPHICS)?;
    list.iter().try_for_each(graphic)
}

fn symbol(symbol: &Symbol, terminals: &BTreeSet<&str>) -> Result<(), Failure> {
    count("symbol units", symbol.units.len(), limits::UNITS)?;
    if symbol.units.is_empty() {
        return Err(invalid(
            "The generator returned a symbol with no units.".into(),
        ));
    }
    unique("symbol unit", symbol.units.iter().map(|u| u.key.as_str()))?;
    let mut drawn = BTreeSet::new();
    for unit in &symbol.units {
        count("symbol pins", unit.pins.len(), limits::TERMINALS)?;
        graphics("symbol graphics", &unit.graphics)?;
        unique(
            "symbol drawing",
            unit.graphics.iter().map(|g| g.key.as_str()),
        )?;
        for pin in &unit.pins {
            if !terminals.contains(pin.terminal.as_str()) {
                return Err(invalid(format!(
                    "The generator drew a pin for terminal \"{}\", which the component does not have.",
                    pin.terminal
                )));
            }
            point(&pin.at)?;
            if pin.length_nm < 0 || pin.length_nm > limits::COORDINATE_NM {
                return Err(invalid(format!(
                    "The generator returned a pin length of {} mm.",
                    mm(pin.length_nm)
                )));
            }
            drawn.insert(pin.terminal.as_str());
        }
    }
    if let Some(missing) = terminals.iter().find(|t| !drawn.contains(**t)) {
        return Err(invalid(format!(
            "The generator's symbol has no pin for terminal \"{missing}\"."
        )));
    }
    Ok(())
}

fn footprint(
    footprint: &Footprint,
    package_terminals: &BTreeSet<&str>,
    anchored: bool,
) -> Result<(), Failure> {
    count("pads", footprint.pads.len(), limits::PADS)?;
    let pads = unique("pad", footprint.pads.iter().map(|p| p.key.as_str()))?;
    count("bridges", footprint.bridges.len(), limits::PADS)?;
    unique("bridge", footprint.bridges.iter().map(|b| b.key.as_str()))?;
    for bridge in &footprint.bridges {
        let ends = unique("bridge pad", bridge.pads.iter().map(String::as_str))?;
        if ends.len() < 2 || !ends.is_subset(&pads) || bridge.outline.len() < 3 {
            return Err(invalid(
                "A bridge needs a polygon and two or more distinct lands of this footprint.".into(),
            ));
        }
        count("bridge points", bridge.outline.len(), limits::POINTS)?;
        bridge.outline.iter().try_for_each(point)?;
    }
    for pad in &footprint.pads {
        // A non-plated hole, a mechanical pad or a fiducial may land none.
        let free = pad.kind.is_some() || pad.hole.as_ref().is_some_and(|h| !h.plated);
        if pad.kind.is_some_and(PadKind::is_fiducial) && !pad.terminal.is_empty() {
            return Err(invalid(format!(
                "The generator's fiducial {} lands terminal \"{}\"; a fiducial lands none.",
                pad.key, pad.terminal
            )));
        }
        let lands_none = free && pad.terminal.is_empty();
        if !(lands_none || package_terminals.contains(pad.terminal.as_str())) {
            return Err(invalid(format!(
                "The generator's pad {} lands terminal \"{}\", which the package does not have.",
                pad.key, pad.terminal
            )));
        }
        point(&pad.at)?;
        // An empty number is an unnumbered pad (a hole of a given land
        // pattern).
        if let Some(number) = &pad.number {
            text("pad number", number)?;
        }
        match &pad.shape {
            PadShape::Rect { size } | PadShape::Oval { size } => {
                positive("pad size", size[0])?;
                positive("pad size", size[1])?;
            }
            PadShape::RoundRect { size, radius_nm } => {
                positive("pad size", size[0])?;
                positive("pad size", size[1])?;
                if *radius_nm < 0
                    || *radius_nm > limits::COORDINATE_NM
                    || radius_nm
                        .checked_mul(2)
                        .is_none_or(|d| d > size[0].min(size[1]))
                {
                    return Err(invalid(format!(
                        "The generator's pad {} has a corner radius larger than half its side.",
                        pad.key
                    )));
                }
            }
            PadShape::Circle { diameter_nm } => positive("pad diameter", *diameter_nm)?,
            PadShape::Polygon { points } => {
                if points.len() < 3 {
                    return Err(invalid(format!(
                        "The generator's pad {} is a polygon of fewer than three points.",
                        pad.key
                    )));
                }
                count("points in one pad", points.len(), limits::POINTS)?;
                points.iter().try_for_each(point)?;
            }
            PadShape::Outline { start, segments } => {
                if segments.len() < 2 {
                    return Err(invalid(format!(
                        "The generator's pad {} is an outline of fewer than two segments.",
                        pad.key
                    )));
                }
                count("segments in one pad", segments.len(), limits::POINTS)?;
                point(start)?;
                for segment in segments {
                    point(&segment.to)?;
                    if segment
                        .bulge_ppb
                        .is_some_and(|b| b.checked_abs().is_none_or(|b| b > MAX_BULGE_PPB))
                    {
                        return Err(invalid(format!(
                            "The generator's pad {} has an arc of a bulge beyond 1000.",
                            pad.key
                        )));
                    }
                }
            }
        }
        if let Some(hole) = &pad.hole {
            match &hole.shape {
                HoleShape::Round { diameter_nm } => positive("hole diameter", *diameter_nm)?,
                HoleShape::Slot { size, .. } => {
                    positive("slot size", size[0])?;
                    positive("slot size", size[1])?;
                }
                HoleShape::Rect { size, .. } => {
                    positive("rect hole size", size[0])?;
                    positive("rect hole size", size[1])?;
                }
            }
            if let Some(offset) = &hole.offset {
                point(offset)?;
            }
        }
        if matches!(pad.mask, Opening::Windows(_)) {
            return Err(invalid(format!(
                "The generator's pad {} gives its solder mask windows; only paste has windows.",
                pad.key
            )));
        }
        if let Opening::Windows(windows) = &pad.paste {
            count("paste windows of one pad", windows.len(), MAX_PASTE_WINDOWS)?;
            for w in windows {
                match w {
                    Window::Rect {
                        min,
                        max,
                        radius_nm,
                    } => {
                        point(min)?;
                        point(max)?;
                        coordinate(*radius_nm)?;
                    }
                    Window::Circle { center, radius_nm } => {
                        point(center)?;
                        positive("paste window radius", *radius_nm)?;
                    }
                    Window::Polygon { points, radii_nm } => {
                        count("points in one paste window", points.len(), limits::POINTS)?;
                        points.iter().try_for_each(point)?;
                        radii_nm.iter().try_for_each(|r| coordinate(*r))?;
                    }
                }
            }
        }
    }
    let terminals_with_pads: BTreeSet<&str> =
        footprint.pads.iter().map(|p| p.terminal.as_str()).collect();
    if let Some(missing) = package_terminals
        .iter()
        .find(|t| !terminals_with_pads.contains(**t))
    {
        return Err(invalid(format!(
            "The generator's footprint has no pad for package terminal \"{missing}\"."
        )));
    }
    if footprint.courtyard.len() < 3 && !(anchored && footprint.courtyard.is_empty()) {
        return Err(invalid(
            "The generator returned no courtyard outline.".into(),
        ));
    }
    count(
        "courtyard points",
        footprint.courtyard.len(),
        limits::POINTS,
    )?;
    footprint.courtyard.iter().try_for_each(point)?;
    count("keep-outs", footprint.keepouts.len(), limits::GRAPHICS)?;
    for keepout in &footprint.keepouts {
        text("keep-out name", &keepout.name)?;
        if keepout.outline.len() < 3 {
            return Err(invalid(format!(
                "The generator's keep-out \"{}\" is an outline of fewer than three points.",
                keepout.name
            )));
        }
        count("keep-out points", keepout.outline.len(), limits::POINTS)?;
        keepout.outline.iter().try_for_each(point)?;
    }
    graphics("silkscreen graphics", &footprint.silk)?;
    graphics("assembly graphics", &footprint.assembly)?;
    unique(
        "footprint drawing",
        footprint
            .silk
            .iter()
            .chain(&footprint.assembly)
            .map(|g| g.key.as_str()),
    )?;
    Ok(())
}

/// Most |bulge| of an outline arc, parts per billion (a bulge of 1000).
const MAX_BULGE_PPB: i64 = 1_000_000_000_000;
/// Most paste windows of one pad (the core's bound).
const MAX_PASTE_WINDOWS: usize = 64;

/// Longest part-file parameter name (as the document bounds it).
const PART_PARAMETER: usize = 64;

/// The 3D model: required, either none of its own (`Model::NoBody`, a
/// part complete as its lands) or a part file named by its SHA-256 (64
/// lower-case hex digits), with at most [`limits::MODEL_VALUES`] whole-number values
/// within the 1 m bound under part-file parameter names. Whether the file
/// is in the generator's bundle, and how it evaluates, the host checks
/// when it makes the part.
fn model(g: &Generation) -> Result<(), Failure> {
    let refuse = |message: String| {
        Failure::one(
            "generator.invalid_model",
            format!("{message} Nothing was changed."),
        )
    };
    let (asset, values) = match &g.model {
        Some(Model::PartFile { asset, values }) => (asset, values),
        // Complete without a body: nothing to name or evaluate.
        Some(Model::NoBody) => return Ok(()),
        None => {
            return Err(refuse(
                "The generator made no 3D model; a part needs one.".into(),
            ));
        }
    };
    let hex = asset.len() == 64
        && asset
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
    if !hex {
        return Err(refuse(format!(
            "The generator names its 3D model's part file \"{asset}\", which is not a SHA-256 (64 lower-case hex digits)."
        )));
    }
    if values.len() > limits::MODEL_VALUES {
        return Err(refuse(format!(
            "The generator gives its part file {} values, more than the {} allowed.",
            values.len(),
            limits::MODEL_VALUES
        )));
    }
    for (name, value) in values {
        let mut chars = name.chars();
        let named = name.len() <= PART_PARAMETER
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !named {
            return Err(refuse(format!(
                "The generator gives a value to \"{name}\", which cannot name a part-file parameter (1 to {PART_PARAMETER} ASCII letters, digits and underscores, not starting with a digit)."
            )));
        }
        match value {
            ParamValue::Int(v) if v.checked_abs().is_some_and(|a| a <= limits::COORDINATE_NM) => {}
            ParamValue::Int(v) => {
                return Err(refuse(format!(
                    "The generator sets the part file's \"{name}\" to {v}, beyond the 1 m bound."
                )));
            }
            _ => {
                return Err(refuse(format!(
                    "The generator sets the part file's \"{name}\" to something other than a whole number."
                )));
            }
        }
    }
    Ok(())
}

/// Each group identifies a separate set of passive terminals. The library
/// checks bridge-to-land contact after expansion into the footprint frame.
fn tie_groups(component: &v1::Component) -> Result<(), Failure> {
    if component.ties.is_empty() {
        return Ok(());
    }
    let passive: BTreeSet<_> = component
        .terminals
        .iter()
        .filter(|t| t.direction == v1::Direction::Passive && t.alternates.is_empty())
        .map(|t| t.key.as_str())
        .collect();
    let mut ids = BTreeSet::new();
    let mut ends = BTreeSet::new();
    for group in &component.ties {
        if group.id == 0 || !ids.insert(group.id) {
            return Err(invalid(
                "Each generated tie group needs a distinct positive id.".into(),
            ));
        }
        if component.assembly != group.form.assembly() {
            return Err(invalid(
                "The assembly of the generated part disagrees with its tie form.".into(),
            ));
        }
        if !(2..=8).contains(&group.ends.len())
            || (group.form == v1::TieForm::ZeroOhm && group.ends.len() != 2)
        {
            return Err(invalid(
                "A tie needs two to eight ends and a 0 Ω link needs two.".into(),
            ));
        }
        for end in &group.ends {
            if !passive.contains(end.as_str()) || !ends.insert(end.as_str()) {
                return Err(invalid(format!(
                    "Tie end {end} must be a passive terminal belonging to just one group."
                )));
            }
        }
    }
    Ok(())
}

/// Check the package's mating ports: bounded count, unique names, in-range
/// coordinates and every contact naming a package terminal.
fn ports(ports: &[v1::MatingPort], package_terminals: &BTreeSet<&str>) -> Result<(), Failure> {
    count("mating ports", ports.len(), limits::PORTS)?;
    unique("mating port", ports.iter().map(|p| p.name.as_str()))?;
    for port in ports {
        port.frame
            .origin_nm
            .iter()
            .try_for_each(|v| coordinate(*v))?;
        coordinate(port.engagement_nm)?;
        if port.engagement_nm < 0 {
            return Err(invalid(format!(
                "The generator gave mating port \"{}\" a negative engagement.",
                port.name
            )));
        }
        if let Some(keepout) = port.keepout {
            positive("port keepout width", keepout.aperture_nm[0])?;
            positive("port keepout height", keepout.aperture_nm[1])?;
            coordinate(keepout.corner_radius_nm)?;
            positive("port keepout reach", keepout.reach_nm)?;
        }
        count("port contacts", port.contacts.len(), limits::TERMINALS)?;
        let mut indices = BTreeSet::new();
        for contact in &port.contacts {
            if contact.index == 0 || !indices.insert(contact.index) {
                return Err(invalid(format!(
                    "The generator gave mating port \"{}\" an invalid or repeated contact index {}.",
                    port.name, contact.index
                )));
            }
            if !package_terminals.contains(contact.terminal.as_str()) {
                return Err(invalid(format!(
                    "The generator binds mating port \"{}\" contact {} to \"{}\", which the package does not have.",
                    port.name, contact.index, contact.terminal
                )));
            }
            contact
                .position_nm
                .iter()
                .try_for_each(|v| coordinate(*v))?;
        }
    }
    Ok(())
}

/// Check a generation for `scope`.
pub fn generation(g: &Generation, scope: Scope) -> Result<(), Failure> {
    count(
        "package terminals",
        g.package.terminals.len(),
        limits::TERMINALS,
    )?;
    let package_terminals = unique(
        "package terminal",
        g.package.terminals.iter().map(String::as_str),
    )?;
    let geometry = &g.package.geometry;
    for v in geometry.envelope_nm {
        positive("package size", v)?;
    }
    if let Some(max_env) = geometry.max_envelope_nm {
        for (i, v) in max_env.into_iter().enumerate() {
            positive("package max size", v)?;
            if v < geometry.envelope_nm[i] {
                return Err(invalid(format!(
                    "The generator returned a package max size of {} mm, smaller than its nominal {} mm.",
                    mm(v),
                    mm(geometry.envelope_nm[i])
                )));
            }
        }
    }
    coordinate(geometry.seating_nm)?;
    // A package without terminals (a fiducial) has no pin 1 and names none.
    let no_pin1 = package_terminals.is_empty() && geometry.pin1.is_empty();
    if !no_pin1 && !package_terminals.contains(geometry.pin1.as_str()) {
        return Err(invalid(format!(
            "The generator names pin 1 \"{}\", which the package does not have.",
            geometry.pin1
        )));
    }
    unique("lead", geometry.leads.iter().map(|l| l.key.as_str()))?;
    for lead in &geometry.leads {
        if !package_terminals.contains(lead.key.as_str()) {
            return Err(invalid(format!(
                "The generator places a lead for \"{}\", which the package does not have.",
                lead.key
            )));
        }
        lead.contact.iter().try_for_each(|v| coordinate(*v))?;
    }
    ports(&g.package.ports, &package_terminals)?;
    // An anchored tie has no board footprint: no body, copper, or courtyard.
    let anchored = g.component.as_ref().is_some_and(|c| {
        !c.ties.is_empty() && c.ties.iter().all(|t| t.form == v1::TieForm::Copper)
    }) && matches!(g.model, Some(Model::NoBody))
        && package_terminals.is_empty()
        && g.binding.is_empty()
        && g.footprint.pads.is_empty()
        && g.footprint.bridges.is_empty();
    footprint(&g.footprint, &package_terminals, anchored)?;
    model(g)?;
    for note in &g.notes {
        text("note", note)?;
    }
    if let Some(marking) = &g.marking {
        self::marking(marking, true)?;
    }
    for field in &g.fields {
        key("field", &field.field)?;
        text("field value", &field.value)?;
    }
    match scope {
        Scope::Package => {
            if g.component.is_some()
                || g.symbol.is_some()
                || !g.binding.is_empty()
                || !g.orderable.is_empty()
            {
                return Err(invalid(
                    "The generator returned a component, symbol, binding or orderable part for a package-only request."
                        .into(),
                ));
            }
        }
        Scope::Component => {
            let (Some(component), Some(sym)) = (&g.component, &g.symbol) else {
                return Err(invalid(
                    "The generator returned no component or no symbol for a complete part.".into(),
                ));
            };
            count("terminals", component.terminals.len(), limits::TERMINALS)?;
            count("orderable parts", g.orderable.len(), limits::ORDERABLE)?;
            let mut mpns = BTreeSet::new();
            for part in &g.orderable {
                let fits = |s: &str| {
                    !s.trim().is_empty()
                        && s.len() <= limits::ORDERABLE_BYTES
                        && !s.chars().any(char::is_control)
                };
                if !fits(&part.manufacturer) || !fits(&part.mpn) {
                    return Err(invalid(format!(
                        "The generator returned an orderable part \"{} {}\" without a printable manufacturer and part number of at most {} bytes each.",
                        part.manufacturer,
                        part.mpn,
                        limits::ORDERABLE_BYTES
                    )));
                }
                if !mpns.insert(part.mpn.as_str()) {
                    return Err(invalid(format!(
                        "The generator returned the orderable part number {} twice.",
                        part.mpn
                    )));
                }
            }
            let terminals = unique(
                "terminal",
                component.terminals.iter().map(|t| t.key.as_str()),
            )?;
            tie_groups(component)?;
            for t in &component.terminals {
                text("terminal name", &t.name)?;
                count(
                    "further functions of a terminal",
                    t.alternates.len(),
                    limits::TERMINAL_ALTERNATES,
                )?;
                if t.drive.is_some()
                    && !matches!(
                        t.direction,
                        v1::Direction::Output | v1::Direction::Bidirectional
                    )
                {
                    return Err(invalid(format!(
                        "The generator gives terminal \"{}\" a drive, which only an output or bidirectional terminal has.",
                        t.key
                    )));
                }
                for (i, d) in t.alternates.iter().enumerate() {
                    if *d == t.direction || t.alternates.get(..i).is_some_and(|a| a.contains(d)) {
                        return Err(invalid(format!(
                            "The generator gives terminal \"{}\" the same function twice.",
                            t.key
                        )));
                    }
                }
            }
            key("designator prefix", &component.prefix)?;
            text("component name", &component.name)?;
            symbol(sym, &terminals)?;
            let mut bound = BTreeSet::new();
            for entry in &g.binding {
                if !package_terminals.contains(entry.package_terminal.as_str()) {
                    return Err(invalid(format!(
                        "The generator binds package terminal \"{}\", which the package does not have.",
                        entry.package_terminal
                    )));
                }
                if !terminals.contains(entry.terminal.as_str()) {
                    return Err(invalid(format!(
                        "The generator binds to terminal \"{}\", which the component does not have.",
                        entry.terminal
                    )));
                }
                if !bound.insert(entry.package_terminal.as_str()) {
                    return Err(invalid(format!(
                        "The generator binds package terminal \"{}\" twice.",
                        entry.package_terminal
                    )));
                }
            }
        }
    }
    Ok(())
}

fn bad(message: String) -> Failure {
    Failure::one(
        "generator.invalid_description",
        format!("{message} The generator was not used."),
    )
}

/// What every plugin's description holds, whatever it offers: ABI 1, an
/// id, a version from 1, unique capabilities, a deterministic plugin
/// whenever a capability is of effect `none`, and `needs` only for a
/// plugin with `read` or `edit` capabilities.
fn plugin(d: &Description) -> Result<(), Failure> {
    if d.abi != sparksmith_generator_abi::v1::ABI {
        return Err(bad(format!(
            "The generator describes itself as ABI {}.",
            d.abi
        )));
    }
    key("generator id", &d.id).map_err(|f| bad(f.to_string()))?;
    text("title", &d.title).map_err(|f| bad(f.to_string()))?;
    text("licence", &d.licence).map_err(|f| bad(f.to_string()))?;
    if d.version == 0 {
        return Err(bad(
            "The generator gives version 0; versions count from 1.".into()
        ));
    }
    count("capabilities", d.capabilities.len(), MAX_CAPABILITIES)
        .map_err(|f| bad(f.to_string()))?;
    unique("capability", d.capabilities.iter().map(|c| c.name.as_str()))
        .map_err(|f| bad(f.to_string()))?;
    if d.capabilities.iter().any(|c| c.effect == Effect::None) && !d.deterministic {
        return Err(bad(
            "The plugin offers a capability of effect none, whose results are hashed, but does not declare itself deterministic.".into(),
        ));
    }
    if d.pure() && !d.needs.is_empty() {
        return Err(bad(
            "The plugin's capabilities are all of effect none, so it can need no catalog module."
                .into(),
        ));
    }
    for need in &d.needs {
        key("needed module", &need.module).map_err(|f| bad(f.to_string()))?;
        if need.class == Effect::None {
            return Err(bad(format!(
                "The plugin needs module \"{}\" for effect none; a need is for read or edit.",
                need.module
            )));
        }
    }
    Ok(())
}

/// Check the description of a harness plugin (`docs/decision-engine.md`):
/// what every plugin's holds ([`plugin`]), and a `step` capability of
/// effect `none` that takes no parameters of its own (its state and its
/// event are the two text parameters of every step).
#[cfg(feature = "step")]
pub fn harness_description(d: &Description) -> Result<(), Failure> {
    use sparksmith_generator_abi::step::STEP;
    plugin(d)?;
    let Some(step) = d.capabilities.iter().find(|c| c.name == STEP) else {
        return Err(bad(format!(
            "The plugin offers no \"{STEP}\" capability, so it runs no workflow."
        )));
    };
    if step.effect != Effect::None {
        return Err(bad(format!(
            "Its \"{STEP}\" capability declares effect {:?}; a step asks the host for everything and is of effect none.",
            step.effect
        )));
    }
    if !step.params.is_empty() || !step.presets.is_empty() || step.part.is_some() {
        return Err(bad(format!(
            "Its \"{STEP}\" capability declares parameters, presets or a part offer; a step takes its state and its event."
        )));
    }
    Ok(())
}

/// Check a generator's description: what every plugin's holds
/// ([`plugin`]), a [`GENERATE_PART`] capability of effect `none` with at
/// least one scope, unique parameter keys, every default of its
/// parameter's type, and presets naming known parameters.
pub fn description(d: &Description) -> Result<(), Failure> {
    plugin(d)?;
    let Some(part) = d.part() else {
        return Err(bad(format!(
            "The plugin offers no \"{GENERATE_PART}\" capability, so it makes no parts."
        )));
    };
    if part.effect != Effect::None {
        return Err(bad(format!(
            "Its \"{GENERATE_PART}\" capability declares effect {:?}; making a part is of effect none.",
            part.effect
        )));
    }
    if d.scopes().is_empty() {
        return Err(bad("The generator offers no scope.".into()));
    }
    unique("parameter", d.params().iter().map(|p| p.key.as_str()))
        .map_err(|f| bad(f.to_string()))?;
    for param in d.params() {
        if !sparksmith_generator_abi::params::valid_quantity_bounds(&param.ty) {
            return Err(bad(format!(
                "Parameter {} has an invalid decimal range.",
                param.key
            )));
        }
        if !crate::params::fits(&param.ty, &param.default) {
            return Err(bad(format!(
                "The default of parameter \"{}\" does not fit its type.",
                param.key
            )));
        }
        if let ParamType::Length { min_nm, max_nm, .. } = param.ty
            && min_nm > max_nm
        {
            return Err(bad(format!(
                "Parameter \"{}\" has an empty range.",
                param.key
            )));
        }
    }
    for param in d.params() {
        form_metadata(d, param)?;
    }
    unique("preset", d.presets().iter().map(|p| p.key.as_str())).map_err(|f| bad(f.to_string()))?;
    for preset in d.presets() {
        for (key, value) in &preset.params {
            let Some(param) = d.params().iter().find(|param| &param.key == key) else {
                return Err(bad(format!(
                    "Preset \"{}\" sets \"{key}\", which is not a parameter.",
                    preset.key
                )));
            };
            if !crate::params::fits(&param.ty, value) {
                return Err(bad(format!(
                    "Preset \"{}\" gives parameter \"{key}\" a value outside its type or range.",
                    preset.key
                )));
            }
        }
    }
    Ok(())
}

/// Most quick picks, followed parameters and condition values one
/// parameter declares.
const MAX_FORM_ITEMS: usize = 32;

/// A parameter's form metadata: quick picks of its type and range, a
/// condition on another parameter by a value of that one's type, followed
/// parameters that exist and are not itself, and a count's step from 1
/// within its range.
fn form_metadata(d: &Description, param: &v1::Param) -> Result<(), Failure> {
    let named = |key: &str| d.params().iter().find(|p| p.key == key);
    let over = |what: &str, n: usize| {
        (n > MAX_FORM_ITEMS).then(|| {
            bad(format!(
                "Parameter \"{}\" declares {n} {what}, more than {MAX_FORM_ITEMS}.",
                param.key
            ))
        })
    };
    for (what, n) in [
        ("quick values", param.quick_values.len()),
        ("parameters it follows", param.derived_from.len()),
        (
            "condition values",
            param.visible_when.as_ref().map_or(0, |w| w.values().len()),
        ),
    ] {
        if let Some(refusal) = over(what, n) {
            return Err(refusal);
        }
    }
    if let Some(value) = param
        .quick_values
        .iter()
        .find(|v| !crate::params::fits(&param.ty, v))
    {
        return Err(bad(format!(
            "Parameter \"{}\" offers the quick value {value:?}, outside its type or range.",
            param.key
        )));
    }
    if let Some(when) = &param.visible_when {
        let Some(other) = named(when.param()).filter(|o| o.key != param.key) else {
            return Err(bad(format!(
                "Parameter \"{}\" is shown by \"{}\", which is not another parameter.",
                param.key,
                when.param()
            )));
        };
        if when.values().is_empty()
            || when
                .values()
                .iter()
                .any(|v| !crate::params::fits(&other.ty, v))
        {
            return Err(bad(format!(
                "Parameter \"{}\" is shown by values of \"{}\" that are not of its type.",
                param.key, other.key
            )));
        }
    }
    for driver in &param.derived_from {
        if driver == &param.key || named(driver).is_none() {
            return Err(bad(format!(
                "Parameter \"{}\" follows \"{driver}\", which is not another parameter.",
                param.key
            )));
        }
    }
    if let ParamType::Count {
        min,
        max,
        step: Some(step),
    } = param.ty
        && (step < 1 || step > max.saturating_sub(min).max(1))
    {
        return Err(bad(format!(
            "Parameter \"{}\" steps by {step}, which is not from 1 to its range.",
            param.key
        )));
    }
    Ok(())
}

/// Most capabilities one plugin offers.
const MAX_CAPABILITIES: usize = 64;

/// A marking's bounds: its lines, surface name, wrap, artwork and (at the
/// top level only) further markings.
fn marking(marking: &v1::Marking, top: bool) -> Result<(), Failure> {
    count("marking lines", marking.lines.len(), limits::MARKING_LINES)?;
    for line in &marking.lines {
        if line.trim().is_empty() || line.len() > limits::MARKING_LINE_BYTES || line.contains('\n')
        {
            return Err(invalid(format!(
                "The generator returned a marking line that is empty, spans lines or is longer than {} bytes.",
                limits::MARKING_LINE_BYTES
            )));
        }
    }
    if let Some(height) = marking.text_height
        && !(1..=limits::COORDINATE_NM).contains(&height)
    {
        return Err(invalid(
            "The generator returned a marking text height that is not a positive length.".into(),
        ));
    }
    if let Some(surface) = &marking.surface {
        key("marking surface", surface)?;
    }
    if let Some([seam, span]) = marking.wrap
        && (!(1..=360_000).contains(&span) || !(-360_000..=360_000).contains(&seam))
    {
        return Err(invalid(
            "The generator returned a marking wrap that starts beyond a turn or spans no angle or more than a turn.".into(),
        ));
    }
    count(
        "marking artwork",
        marking.artwork.len(),
        limits::MARKING_ARTWORK,
    )?;
    for art in &marking.artwork {
        if art.svg.is_empty() || art.svg.len() > limits::MARKING_SVG_BYTES {
            return Err(invalid(format!(
                "The generator returned marking artwork that is empty or larger than {} bytes.",
                limits::MARKING_SVG_BYTES
            )));
        }
        if !art
            .size
            .iter()
            .all(|s| *s > 0 && *s <= limits::COORDINATE_NM)
        {
            return Err(invalid(
                "The generator returned marking artwork without a positive size.".into(),
            ));
        }
    }
    count("marking codes", marking.codes.len(), limits::MARKING_CODES)?;
    for (mpn, code) in &marking.codes {
        let bad = |t: &str| {
            t.trim().is_empty()
                || t.len() > limits::MARKING_CODE_BYTES
                || t.chars().any(char::is_control)
        };
        if bad(mpn) || bad(code) {
            return Err(invalid(format!(
                "The generator returned a marking code entry that is empty, longer than {} bytes or holds a control character.",
                limits::MARKING_CODE_BYTES
            )));
        }
    }
    if !top && !marking.decals.is_empty() {
        return Err(invalid(
            "The generator returned a further marking with further markings of its own.".into(),
        ));
    }
    count(
        "further markings",
        marking.decals.len(),
        limits::MARKING_DECALS,
    )?;
    for decal in &marking.decals {
        self::marking(decal, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::description;
    use sparksmith_generator_abi::v1::{
        ABI, Capability, Description, Effect, GENERATE_PART, Need, PartOffer, Scope,
    };

    #[test]
    fn independent_groups_have_distinct_ids_and_disjoint_passive_ends() {
        use sparksmith_generator_abi::v1::{
            Assembly, Component, Direction, Terminal, Tie, TieForm,
        };

        let terminals = ["a", "b", "c", "d"]
            .map(|key| Terminal {
                key: key.into(),
                name: key.into(),
                direction: Direction::Passive,
                alternates: Vec::new(),
                drive: None,
                unconnected: None,
            })
            .into();
        let group = |id, pair: [&str; 2]| Tie {
            id,
            form: TieForm::Copper,
            ends: pair.map(String::from).into(),
        };
        let mut component = Component {
            name: "Two ties".into(),
            prefix: "NT".into(),
            fields: Vec::new(),
            terminals,
            ties: vec![group(2, ["a", "b"]), group(5, ["c", "d"])],
            assembly: Assembly::CopperOnly,
        };
        assert!(super::tie_groups(&component).is_ok());
        component.ties[1] = group(2, ["c", "d"]);
        assert!(super::tie_groups(&component).is_err());
        component.ties[1] = group(5, ["b", "d"]);
        assert!(super::tie_groups(&component).is_err());
    }

    pub fn fixture() -> Description {
        Description {
            abi: ABI,
            id: "fixture".into(),
            version: 1,
            title: "Fixture".into(),
            licence: "MIT".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: GENERATE_PART.into(),
                effect: Effect::None,
                title: None,
                params: Vec::new(),
                rules: Vec::new(),
                presets: Vec::new(),
                part: Some(PartOffer {
                    families: Vec::new(),
                    scopes: vec![Scope::Package],
                    grammar: Vec::new(),
                    instance_fields: Vec::new(),
                }),
            }],
            needs: Vec::new(),
        }
    }

    fn refusal(d: &Description) -> String {
        description(d)
            .err()
            .map(|f| f.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn quantity_defaults_and_presets_must_fit_at_installation() {
        use sparksmith_generator_abi::v1::{Basis, Param, ParamType, ParamValue, Preset};
        let mut d = fixture();
        d.capabilities[0].params.push(Param {
            key: "volts".into(),
            label: "Voltage".into(),
            ty: ParamType::Quantity {
                kind: "voltage".into(),
                unit: "V".into(),
                min: Some("1".into()),
                max: Some("5".into()),
            },
            default: ParamValue::Text("200".into()),
            ..Param::BLANK
        });
        assert!(refusal(&d).contains("volts"));
        d.capabilities[0].params[0].default = ParamValue::Text("3".into());
        assert!(description(&d).is_ok());
        d.capabilities[0].presets.push(Preset {
            key: "sample".into(),
            name: "Sample".into(),
            aliases: vec![],
            description: String::new(),
            citation: None,
            basis: Basis::Estimated,
            note: None,
            params: [("volts".into(), ParamValue::Text("abc".into()))].into(),
        });
        assert!(refusal(&d).contains("sample"));
    }

    /// A form's metadata must name real parameters with values of their
    /// types: a bad condition, quick pick, followed parameter or step is
    /// refused at installation rather than met in a form.
    #[test]
    fn form_metadata_must_fit_the_parameters_it_names() {
        use sparksmith_generator_abi::v1::{Param, ParamType, ParamValue, VisibleWhen};
        let with = |extra: Param| {
            let mut d = fixture();
            d.capabilities[0].params.push(Param {
                key: "style".into(),
                label: "Style".into(),
                ty: ParamType::Enum {
                    choices: vec![sparksmith_generator_abi::v1::Choice {
                        key: "pin".into(),
                        label: "Pin".into(),
                    }],
                },
                default: ParamValue::Text("pin".into()),
                ..Param::BLANK
            });
            d.capabilities[0].params.push(extra);
            d
        };
        let pins = Param {
            key: "pins".into(),
            label: "Pins".into(),
            ty: ParamType::Count {
                min: 2,
                max: 64,
                step: Some(2),
            },
            default: ParamValue::Int(8),
            quick_values: vec![ParamValue::Int(8), ParamValue::Int(16)],
            derived_from: vec!["style".into()],
            visible_when: Some(VisibleWhen::Equals {
                param: "style".into(),
                values: vec![ParamValue::Text("pin".into())],
            }),
            ..Param::BLANK
        };
        assert!(description(&with(pins.clone())).is_ok());
        let bad = [
            Param {
                quick_values: vec![ParamValue::Int(100)],
                ..pins.clone()
            },
            Param {
                derived_from: vec!["nothing".into()],
                ..pins.clone()
            },
            Param {
                derived_from: vec!["pins".into()],
                ..pins.clone()
            },
            Param {
                visible_when: Some(VisibleWhen::Equals {
                    param: "nothing".into(),
                    values: vec![ParamValue::Text("pin".into())],
                }),
                ..pins.clone()
            },
            Param {
                visible_when: Some(VisibleWhen::NotEquals {
                    param: "style".into(),
                    values: vec![ParamValue::Int(3)],
                }),
                ..pins.clone()
            },
            Param {
                ty: ParamType::Count {
                    min: 2,
                    max: 64,
                    step: Some(0),
                },
                ..pins.clone()
            },
        ];
        for param in bad {
            assert!(refusal(&with(param.clone())).contains("pins"), "{param:?}");
        }
    }

    #[test]
    fn a_generator_at_version_0_is_refused() {
        let mut d = fixture();
        assert!(description(&d).is_ok());
        d.version = 0;
        assert!(refusal(&d).contains("version 0; versions count from 1"));
    }

    #[test]
    fn effects_needs_and_determinism_are_checked() {
        let mut d = fixture();
        d.deterministic = false;
        assert!(refusal(&d).contains("does not declare itself deterministic"));
        let mut d = fixture();
        d.needs.push(Need {
            module: "layout".into(),
            major: 1,
            minor: 0,
            class: Effect::Edit,
        });
        assert!(refusal(&d).contains("can need no catalog module"));
        // A plugin that also offers an edit command may need modules.
        d.capabilities.push(Capability {
            name: "vias".into(),
            effect: Effect::Edit,
            title: None,
            params: Vec::new(),
            rules: Vec::new(),
            presets: Vec::new(),
            part: None,
        });
        assert!(description(&d).is_ok());
        let mut d = fixture();
        if let Some(c) = d.capabilities.first_mut() {
            c.effect = Effect::Read;
        }
        assert!(refusal(&d).contains("making a part is of effect none"));
    }
}
