//! Native, sandboxed, convention-checked SolidCraft 3D part-file authoring
//! (Sparksmith v0.3.3 Pillar 2A).
//!
//! Translates a bounded, deterministic [`PartFileSpec`] into a `.solidcraft`
//! design through SolidCraft's public [`Session`] commands, assigns Sparksmith
//! material appearances ([`super::look`]), creates conventional marking planes
//! (`marking-<name>`), pin-1 markers (`pin1`) and package opening datums
//! (`opening` / `opening-<suffix>`), serializes deterministic `.solidcraft`
//! bytes, and immediately checks them with [`part_file::evaluate`].

use super::look;
use super::part_file::{self, EvaluatedPart, PartReport, PartValues};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use solidcraft_engine::Session;
use sparksmith_core::library::datum::{DatumName, PART_FILE_OPENING};
use sparksmith_core::library::package_model::part_parameter_name_ok;
use sparksmith_core::materials::MaterialId;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Maximum length of titles, feature names and body names, in bytes.
pub const MAX_NAME_LEN: usize = 128;
/// Maximum length of a parameter comment, in bytes.
pub const MAX_COMMENT_LEN: usize = 256;
/// Maximum number of user parameters in one [`PartFileSpec`].
pub const MAX_PARAMETERS: usize = 64;
/// Maximum number of operations in one [`PartFileSpec`].
pub const MAX_OPERATIONS: usize = 128;
/// Maximum coordinate magnitude (mm).
pub const MAX_COORD_MM: f64 = 1000.0;
/// Maximum positive dimension (length, width, height, radius, spacing, mm).
pub const MAX_DIM_MM: f64 = 1000.0;
/// Maximum user parameter value magnitude (in its own unit).
pub const MAX_PARAM_VALUE: f64 = 10_000.0;
/// Minimum and maximum vertices in an [`SolidOp::ExtrudePolygon`].
pub const MIN_POLY_POINTS: usize = 3;
pub const MAX_POLY_POINTS: usize = 64;
/// Maximum edge picks in a fillet or chamfer.
pub const MAX_EDGES: usize = 64;
/// Maximum target or source names in a boolean or pattern op.
pub const MAX_TARGETS: usize = 64;
/// Maximum count along one pattern direction.
pub const MAX_PATTERN_COUNT: u32 = 64;
/// Maximum total instances (`count1 * count2`) in a rectangular pattern.
pub const MAX_PATTERN_INSTANCES: u32 = 256;

/// Complete, bounded specification for authoring a SolidCraft `.solidcraft` part file.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartFileSpec {
    /// Design title (1..=128 printable characters).
    pub title: String,
    /// Optional declared depth below the seating plane (`z = 0`) in mm for
    /// mid-mount connectors whose body intentionally sits inside a board cutout
    /// (`0.0..=25.0`). Emits a `mid_mount_depth` length parameter when > 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_mount_depth_mm: Option<f64>,
    /// Optional user parameters (at most 64).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<PartParamSpec>,
    /// Bounded sequence of CAD and convention operations (1..=128).
    pub operations: Vec<SolidOp>,
}

/// One user parameter on the authored part file.
///
/// Provide exactly one of `value_mm`, `value_deg`, `value_number` or `value_count`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartParamSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_number: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// Boolean operation for solid creation primitives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BoolOp {
    #[default]
    New,
    Join,
    Cut,
}

impl BoolOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Join => "join",
            Self::Cut => "cut",
        }
    }
}

/// Sketch plane for [`SolidOp::ExtrudePolygon`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum SketchPlane {
    #[default]
    #[serde(alias = "xy")]
    XY,
    #[serde(alias = "xz")]
    XZ,
    #[serde(alias = "yz")]
    YZ,
}

impl SketchPlane {
    fn as_str(self) -> &'static str {
        match self {
            Self::XY => "XY",
            Self::XZ => "XZ",
            Self::YZ => "YZ",
        }
    }
}

fn default_z_axis() -> [f64; 3] {
    [0.0, 0.0, 1.0]
}

/// One bounded CAD or convention operation inside a [`PartFileSpec`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SolidOp {
    Box {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_name: Option<String>,
        corner: [f64; 3],
        length: f64,
        width: f64,
        height: f64,
        #[serde(default)]
        operation: BoolOp,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        material: Option<String>,
    },
    Cylinder {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_name: Option<String>,
        center: [f64; 3],
        #[serde(default = "default_z_axis")]
        axis: [f64; 3],
        radius: f64,
        height: f64,
        #[serde(default)]
        operation: BoolOp,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        material: Option<String>,
    },
    ExtrudePolygon {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plane: Option<SketchPlane>,
        #[serde(default)]
        z: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<f64>,
        points: Vec<[f64; 2]>,
        height: f64,
        #[serde(default)]
        operation: BoolOp,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        material: Option<String>,
    },
    Fillet {
        name: String,
        body: String,
        radius: f64,
        edges: Vec<[f64; 3]>,
    },
    Chamfer {
        name: String,
        body: String,
        distance: f64,
        edges: Vec<[f64; 3]>,
    },
    PatternRect {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bodies: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        dir1: [f64; 3],
        count1: u32,
        spacing1: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir2: Option<[f64; 3]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count2: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spacing2: Option<f64>,
    },
    Appearance {
        body: String,
        material: String,
    },
    MarkingPlane {
        name: String,
        origin: [f64; 3],
        u: [f64; 3],
        normal: [f64; 3],
        size_u: f64,
        size_v: f64,
    },
    Pin1 {
        at: [f64; 3],
    },
    DatumOpening {
        name: String,
        origin: [f64; 3],
        u: [f64; 3],
        normal: [f64; 3],
        size_u: f64,
        size_v: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        radius: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clearance: Option<f64>,
    },
}

/// The result of authoring and convention-checking a [`PartFileSpec`].
#[derive(Clone, Debug)]
pub struct AuthoredPartFile {
    pub bytes: Vec<u8>,
    pub evaluated: Arc<EvaluatedPart>,
    pub report: PartReport,
}

/// A validated parameter row ready for SolidCraft's `parameters.import`.
struct ParamRow {
    name: String,
    expression: String,
    unit: &'static str,
    comment: String,
}

/// Build a `.solidcraft` part file from `spec` and evaluate it through
/// [`part_file::evaluate`].
///
/// Validates all bounds, names, vectors and material references before
/// touching the SolidCraft engine.
pub fn build_and_check(spec: &PartFileSpec) -> Result<AuthoredPartFile> {
    let param_rows = validate_spec(spec)?;

    crate::ensure_engine_commands();
    let mut session = Session::default();
    exec(&mut session, "file.new", json!({ "name": spec.title }))?;

    if !param_rows.is_empty() {
        let rows: Vec<Value> = param_rows
            .iter()
            .map(|r| {
                json!({
                    "name": r.name,
                    "expression": r.expression,
                    "unit": r.unit,
                    "comment": r.comment,
                })
            })
            .collect();
        let text = serde_json::to_string(&rows)?;
        exec(&mut session, "parameters.import", json!({ "text": text }))?;
    }

    for (idx, op) in spec.operations.iter().enumerate() {
        execute_op(&mut session, idx, op)?;
    }

    session.refresh();
    let bytes = solidcraft_engine::io::write_design(&session.doc).map_err(|e| Error::Engine {
        command: "io.write_design".into(),
        message: e.to_string(),
    })?;

    let evaluated = part_file::evaluate(&bytes, &PartValues::new())?;
    let report = evaluated.report();
    Ok(AuthoredPartFile {
        bytes,
        evaluated,
        report,
    })
}

fn validate_spec(spec: &PartFileSpec) -> Result<Vec<ParamRow>> {
    check_label(&spec.title, MAX_NAME_LEN, "title")?;
    if spec.parameters.len() > MAX_PARAMETERS {
        return Err(Error::Invalid(format!(
            "part_file_author.parameters: {} parameters given; at most {MAX_PARAMETERS}",
            spec.parameters.len()
        )));
    }
    if spec.operations.is_empty() || spec.operations.len() > MAX_OPERATIONS {
        return Err(Error::Invalid(format!(
            "part_file_author.operations: {} operations given; expected 1..={MAX_OPERATIONS}",
            spec.operations.len()
        )));
    }

    let mut rows = Vec::new();
    let mut param_names = BTreeSet::new();
    let mut add_param = |row: ParamRow| -> Result<()> {
        if !param_names.insert(row.name.clone()) {
            return Err(Error::Invalid(format!(
                "part_file_author.parameters: duplicate parameter '{}'",
                row.name
            )));
        }
        rows.push(row);
        Ok(())
    };

    for p in &spec.parameters {
        if !part_parameter_name_ok(&p.name) {
            return Err(Error::Invalid(format!(
                "part_file_author.parameters: '{}' is not a valid parameter name",
                p.name.chars().take(64).collect::<String>()
            )));
        }
        let comment = match &p.comment {
            Some(c) => {
                if c.len() > MAX_COMMENT_LEN || c.chars().any(char::is_control) {
                    return Err(Error::Invalid(format!(
                        "part_file_author.parameters: comment for '{}' must be printable and at most {MAX_COMMENT_LEN} bytes",
                        p.name
                    )));
                }
                c.clone()
            }
            None => String::new(),
        };
        let (expression, unit) = param_value_expr(p)?;
        add_param(ParamRow {
            name: p.name.clone(),
            expression,
            unit,
            comment,
        })?;
    }

    if let Some(depth) = spec.mid_mount_depth_mm {
        if !depth.is_finite() || !(0.0..=25.0).contains(&depth) {
            return Err(Error::Invalid(format!(
                "part_file_author.mid_mount_depth: mid_mount_depth_mm must be finite and within 0..=25 mm (got {depth})"
            )));
        }
        if let Some(existing) = spec
            .parameters
            .iter()
            .find(|p| p.name == "mid_mount_depth")
        {
            match existing.value_mm {
                Some(v) if (v - depth).abs() <= 1e-6 => {}
                _ => {
                    return Err(Error::Invalid(format!(
                        "part_file_author.mid_mount_depth: mid_mount_depth_mm ({depth} mm) conflicts with explicit parameter 'mid_mount_depth'"
                    )));
                }
            }
        } else if depth > 0.0 {
            add_param(ParamRow {
                name: "mid_mount_depth".into(),
                expression: format!("{depth} mm"),
                unit: "mm",
                comment: "mid-mount body depth below board seating plane z = 0".into(),
            })?;
        }
    }

    let mut has_pin1 = false;
    for (idx, op) in spec.operations.iter().enumerate() {
        validate_op(idx, op, &mut has_pin1, &mut add_param)?;
    }

    Ok(rows)
}

fn param_value_expr(p: &PartParamSpec) -> Result<(String, &'static str)> {
    let count = usize::from(p.value_mm.is_some())
        + usize::from(p.value_deg.is_some())
        + usize::from(p.value_number.is_some())
        + usize::from(p.value_count.is_some());
    if count != 1 {
        return Err(Error::Invalid(format!(
            "part_file_author.parameters: '{}' must set exactly one of value_mm, value_deg, value_number, value_count",
            p.name
        )));
    }
    if let Some(v) = p.value_mm {
        check_param_float(v, &p.name, "value_mm")?;
        return Ok((format!("{v} mm"), "mm"));
    }
    if let Some(v) = p.value_deg {
        check_param_float(v, &p.name, "value_deg")?;
        return Ok((format!("{v} deg"), "deg"));
    }
    if let Some(v) = p.value_number {
        check_param_float(v, &p.name, "value_number")?;
        return Ok((format!("{v}"), ""));
    }
    if let Some(v) = p.value_count {
        if f64::from(v) > MAX_PARAM_VALUE {
            return Err(Error::Invalid(format!(
                "part_file_author.parameters: '{}' value_count {v} exceeds {MAX_PARAM_VALUE}",
                p.name
            )));
        }
        return Ok((format!("{v}"), ""));
    }
    Err(Error::Invalid(format!(
        "part_file_author.parameters: '{}' has no value",
        p.name
    )))
}

fn check_param_float(v: f64, name: &str, field: &str) -> Result<()> {
    if !v.is_finite() || v.abs() > MAX_PARAM_VALUE {
        return Err(Error::Invalid(format!(
            "part_file_author.parameters: '{name}' {field} must be finite and within ±{MAX_PARAM_VALUE}"
        )));
    }
    Ok(())
}

fn validate_op(
    idx: usize,
    op: &SolidOp,
    has_pin1: &mut bool,
    add_param: &mut impl FnMut(ParamRow) -> Result<()>,
) -> Result<()> {
    let ctx = format!("operations[{idx}]");
    match op {
        SolidOp::Box {
            name,
            body_name,
            corner,
            length,
            width,
            height,
            operation,
            targets,
            material,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            if let Some(bn) = body_name {
                check_label(bn, MAX_NAME_LEN, &format!("{ctx}.body_name"))?;
            }
            check_point3(*corner, &format!("{ctx}.corner"))?;
            check_pos_dim(*length, &format!("{ctx}.length"))?;
            check_pos_dim(*width, &format!("{ctx}.width"))?;
            check_pos_dim(*height, &format!("{ctx}.height"))?;
            validate_bool_targets(*operation, targets, &ctx)?;
            if let Some(m) = material {
                let _ = resolve_material(m)?;
            }
        }
        SolidOp::Cylinder {
            name,
            body_name,
            center,
            axis,
            radius,
            height,
            operation,
            targets,
            material,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            if let Some(bn) = body_name {
                check_label(bn, MAX_NAME_LEN, &format!("{ctx}.body_name"))?;
            }
            check_point3(*center, &format!("{ctx}.center"))?;
            let _ = normalize_vec3(*axis, &format!("{ctx}.axis"))?;
            check_pos_dim(*radius, &format!("{ctx}.radius"))?;
            check_pos_dim(*height, &format!("{ctx}.height"))?;
            validate_bool_targets(*operation, targets, &ctx)?;
            if let Some(m) = material {
                let _ = resolve_material(m)?;
            }
        }
        SolidOp::ExtrudePolygon {
            name,
            body_name,
            plane: _,
            z,
            offset,
            points,
            height,
            operation,
            targets,
            material,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            if let Some(bn) = body_name {
                check_label(bn, MAX_NAME_LEN, &format!("{ctx}.body_name"))?;
            }
            check_coord(*z, &format!("{ctx}.z"))?;
            if let Some(off) = offset {
                check_coord(*off, &format!("{ctx}.offset"))?;
                if z.abs() > 1e-12 {
                    return Err(Error::Invalid(format!(
                        "part_file_author.{ctx}: cannot specify both non-zero z ({z}) and offset ({off})"
                    )));
                }
            }
            validate_polygon(points, &ctx)?;
            check_pos_dim(*height, &format!("{ctx}.height"))?;
            validate_bool_targets(*operation, targets, &ctx)?;
            if let Some(m) = material {
                let _ = resolve_material(m)?;
            }
        }
        SolidOp::Fillet {
            name,
            body,
            radius,
            edges,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            check_label(body, MAX_NAME_LEN, &format!("{ctx}.body"))?;
            check_pos_dim(*radius, &format!("{ctx}.radius"))?;
            validate_edges(edges, &ctx)?;
        }
        SolidOp::Chamfer {
            name,
            body,
            distance,
            edges,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            check_label(body, MAX_NAME_LEN, &format!("{ctx}.body"))?;
            check_pos_dim(*distance, &format!("{ctx}.distance"))?;
            validate_edges(edges, &ctx)?;
        }
        SolidOp::PatternRect {
            name,
            bodies,
            features,
            dir1,
            count1,
            spacing1,
            dir2,
            count2,
            spacing2,
        } => {
            check_label(name, MAX_NAME_LEN, &format!("{ctx}.name"))?;
            if bodies.is_empty() && features.is_empty() {
                return Err(Error::Invalid(format!(
                    "{ctx}: pattern_rect requires at least one body or feature"
                )));
            }
            if bodies.len() > MAX_TARGETS || features.len() > MAX_TARGETS {
                return Err(Error::Invalid(format!(
                    "{ctx}: pattern_rect accepts at most {MAX_TARGETS} bodies or features"
                )));
            }
            for b in bodies {
                check_label(b, MAX_NAME_LEN, &format!("{ctx}.bodies"))?;
            }
            for f in features {
                check_label(f, MAX_NAME_LEN, &format!("{ctx}.features"))?;
            }
            let _ = normalize_vec3(*dir1, &format!("{ctx}.dir1"))?;
            if *count1 == 0 || *count1 > MAX_PATTERN_COUNT {
                return Err(Error::Invalid(format!(
                    "{ctx}.count1: {count1} out of range 1..={MAX_PATTERN_COUNT}"
                )));
            }
            check_pos_dim(*spacing1, &format!("{ctx}.spacing1"))?;
            match (dir2, count2, spacing2) {
                (None, None, None) => {}
                (Some(d2), Some(c2), Some(s2)) => {
                    let _ = normalize_vec3(*d2, &format!("{ctx}.dir2"))?;
                    if *c2 == 0 || *c2 > MAX_PATTERN_COUNT {
                        return Err(Error::Invalid(format!(
                            "{ctx}.count2: {c2} out of range 1..={MAX_PATTERN_COUNT}"
                        )));
                    }
                    check_pos_dim(*s2, &format!("{ctx}.spacing2"))?;
                    let total = count1.saturating_mul(*c2);
                    if total > MAX_PATTERN_INSTANCES {
                        return Err(Error::Invalid(format!(
                            "{ctx}: pattern_rect total instances {total} exceeds {MAX_PATTERN_INSTANCES}"
                        )));
                    }
                }
                _ => {
                    return Err(Error::Invalid(format!(
                        "{ctx}: dir2, count2 and spacing2 must be either all set or all omitted"
                    )));
                }
            }
        }
        SolidOp::Appearance { body, material } => {
            check_label(body, MAX_NAME_LEN, &format!("{ctx}.body"))?;
            let _ = resolve_material(material)?;
        }
        SolidOp::MarkingPlane {
            name,
            origin,
            u,
            normal,
            size_u,
            size_v,
        } => {
            let (plane_name, stem) = resolve_marking_name(name, &ctx)?;
            check_point3(*origin, &format!("{ctx}.origin"))?;
            let _ = orthonormal_frame(*u, *normal, &ctx)?;
            check_pos_dim(*size_u, &format!("{ctx}.size_u"))?;
            check_pos_dim(*size_v, &format!("{ctx}.size_v"))?;
            add_param(ParamRow {
                name: format!("marking_{stem}_u"),
                expression: format!("{size_u} mm"),
                unit: "mm",
                comment: format!("{plane_name} size along u"),
            })?;
            add_param(ParamRow {
                name: format!("marking_{stem}_v"),
                expression: format!("{size_v} mm"),
                unit: "mm",
                comment: format!("{plane_name} size along v"),
            })?;
        }
        SolidOp::Pin1 { at } => {
            if *has_pin1 {
                return Err(Error::Invalid(format!(
                    "{ctx}: duplicate pin1 operation (at most one pin1 point per part file)"
                )));
            }
            *has_pin1 = true;
            check_point3(*at, &format!("{ctx}.at"))?;
        }
        SolidOp::DatumOpening {
            name,
            origin,
            u,
            normal,
            size_u,
            size_v,
            radius,
            depth,
            clearance,
        } => {
            let (plane_name, stem) = resolve_opening_name(name, &ctx)?;
            check_point3(*origin, &format!("{ctx}.origin"))?;
            let _ = orthonormal_frame(*u, *normal, &ctx)?;
            check_pos_dim(*size_u, &format!("{ctx}.size_u"))?;
            check_pos_dim(*size_v, &format!("{ctx}.size_v"))?;
            add_param(ParamRow {
                name: format!("{stem}_u"),
                expression: format!("{size_u} mm"),
                unit: "mm",
                comment: format!("{plane_name} opening width"),
            })?;
            add_param(ParamRow {
                name: format!("{stem}_v"),
                expression: format!("{size_v} mm"),
                unit: "mm",
                comment: format!("{plane_name} opening height"),
            })?;
            if let Some(r) = radius {
                check_pos_dim(*r, &format!("{ctx}.radius"))?;
                if 2.0 * r > size_u.min(*size_v) + 1e-9 {
                    return Err(Error::Invalid(format!(
                        "{ctx}.radius: corner radius {r} mm exceeds half the smaller side"
                    )));
                }
                add_param(ParamRow {
                    name: format!("{stem}_r"),
                    expression: format!("{r} mm"),
                    unit: "mm",
                    comment: format!("{plane_name} corner radius"),
                })?;
            }
            if let Some(d) = depth {
                check_pos_dim(*d, &format!("{ctx}.depth"))?;
                add_param(ParamRow {
                    name: format!("{stem}_depth"),
                    expression: format!("{d} mm"),
                    unit: "mm",
                    comment: format!("{plane_name} swept depth"),
                })?;
            }
            if let Some(c) = clearance {
                check_pos_dim(*c, &format!("{ctx}.clearance"))?;
                add_param(ParamRow {
                    name: format!("{stem}_clearance"),
                    expression: format!("{c} mm"),
                    unit: "mm",
                    comment: format!("{plane_name} recommended clearance"),
                })?;
            }
        }
    }
    Ok(())
}

fn execute_op(session: &mut Session, idx: usize, op: &SolidOp) -> Result<()> {
    match op {
        SolidOp::Box {
            name,
            body_name,
            corner,
            length,
            width,
            height,
            operation,
            targets,
            material,
        } => {
            let mut params = Map::new();
            params.insert("name".into(), json!(name));
            params.insert("corner".into(), json!(corner));
            params.insert("length".into(), json!(length));
            params.insert("width".into(), json!(width));
            params.insert("height".into(), json!(height));
            params.insert("operation".into(), json!(operation.as_str()));
            let effective_body = body_name.as_deref().unwrap_or(name.as_str());
            if *operation == BoolOp::New {
                params.insert("body_name".into(), json!(effective_body));
            } else {
                params.insert("targets".into(), json!(targets));
            }
            let reply = exec(session, "solid.box", Value::Object(params))?;
            if *operation == BoolOp::New
                && let Some(mat_str) = material
            {
                let mat = resolve_material(mat_str)?;
                let bodies = created_body_names(&reply, effective_body);
                assign_look(session, &bodies, mat)?;
            }
        }
        SolidOp::Cylinder {
            name,
            body_name,
            center,
            axis,
            radius,
            height,
            operation,
            targets,
            material,
        } => {
            let axis_unit = normalize_vec3(*axis, "cylinder.axis")?;
            let mut params = Map::new();
            params.insert("name".into(), json!(name));
            params.insert("base".into(), json!(center));
            params.insert("axis".into(), json!(axis_unit));
            params.insert("radius".into(), json!(radius));
            params.insert("height".into(), json!(height));
            params.insert("operation".into(), json!(operation.as_str()));
            let effective_body = body_name.as_deref().unwrap_or(name.as_str());
            if *operation == BoolOp::New {
                params.insert("body_name".into(), json!(effective_body));
            } else {
                params.insert("targets".into(), json!(targets));
            }
            let reply = exec(session, "solid.cylinder", Value::Object(params))?;
            if *operation == BoolOp::New
                && let Some(mat_str) = material
            {
                let mat = resolve_material(mat_str)?;
                let bodies = created_body_names(&reply, effective_body);
                assign_look(session, &bodies, mat)?;
            }
        }
        SolidOp::ExtrudePolygon {
            name,
            body_name,
            plane,
            z,
            offset,
            points,
            height,
            operation,
            targets,
            material,
        } => {
            let sketch_plane = plane.unwrap_or_default();
            let effective_offset = offset.unwrap_or(*z);
            let sketch_name = format!("{name} sketch #{idx}");
            let mut sketch_params = Map::new();
            sketch_params.insert("plane".into(), json!(sketch_plane.as_str()));
            if effective_offset.abs() > 1e-12 {
                sketch_params.insert("offset".into(), json!(effective_offset));
            }
            sketch_params.insert("name".into(), json!(sketch_name));
            exec(session, "sketch.create", Value::Object(sketch_params))?;
            exec(
                session,
                "sketch.line",
                json!({ "points": points, "closed": true }),
            )?;
            exec(session, "sketch.finish", json!({}))?;

            let mut extrude_params = Map::new();
            extrude_params.insert("sketch".into(), json!(sketch_name));
            extrude_params.insert("distance".into(), json!(height));
            extrude_params.insert("operation".into(), json!(operation.as_str()));
            extrude_params.insert("name".into(), json!(name));
            let effective_body = body_name.as_deref().unwrap_or(name.as_str());
            if *operation == BoolOp::New {
                extrude_params.insert("body_name".into(), json!(effective_body));
            } else {
                extrude_params.insert("targets".into(), json!(targets));
            }
            let reply = exec(session, "solid.extrude", Value::Object(extrude_params))?;
            if *operation == BoolOp::New
                && let Some(mat_str) = material
            {
                let mat = resolve_material(mat_str)?;
                let bodies = created_body_names(&reply, effective_body);
                assign_look(session, &bodies, mat)?;
            }
        }
        SolidOp::Fillet {
            name,
            body,
            radius,
            edges,
        } => {
            exec(
                session,
                "solid.fillet",
                json!({
                    "name": name,
                    "body": body,
                    "radius": radius,
                    "edges": edges,
                }),
            )?;
        }
        SolidOp::Chamfer {
            name,
            body,
            distance,
            edges,
        } => {
            exec(
                session,
                "solid.chamfer",
                json!({
                    "name": name,
                    "body": body,
                    "distance": distance,
                    "edges": edges,
                }),
            )?;
        }
        SolidOp::PatternRect {
            name,
            bodies,
            features,
            dir1,
            count1,
            spacing1,
            dir2,
            count2,
            spacing2,
        } => {
            let d1 = normalize_vec3(*dir1, "pattern_rect.dir1")?;
            let mut params = Map::new();
            params.insert("name".into(), json!(name));
            if !bodies.is_empty() {
                params.insert("bodies".into(), json!(bodies));
            }
            if !features.is_empty() {
                params.insert("features".into(), json!(features));
            }
            params.insert("dir1".into(), json!(d1));
            params.insert("count1".into(), json!(count1));
            params.insert("spacing1".into(), json!(spacing1));
            if let (Some(d2), Some(c2), Some(s2)) = (dir2, count2, spacing2) {
                let d2 = normalize_vec3(*d2, "pattern_rect.dir2")?;
                params.insert("dir2".into(), json!(d2));
                params.insert("count2".into(), json!(c2));
                params.insert("spacing2".into(), json!(s2));
            }
            exec(session, "solid.pattern.rectangular", Value::Object(params))?;
        }
        SolidOp::Appearance { body, material } => {
            let mat = resolve_material(material)?;
            assign_look(session, std::slice::from_ref(body), mat)?;
        }
        SolidOp::MarkingPlane {
            name,
            origin,
            u,
            normal,
            ..
        } => {
            let (plane_name, _) = resolve_marking_name(name, "marking_plane")?;
            let (x_dir, y_dir) = orthonormal_frame(*u, *normal, "marking_plane")?;
            exec(
                session,
                "construct.plane.offset",
                json!({
                    "base": {
                        "origin": origin,
                        "x_dir": x_dir,
                        "y_dir": y_dir,
                    },
                    "offset": 0.0,
                    "name": plane_name,
                }),
            )?;
        }
        SolidOp::Pin1 { at } => {
            exec(
                session,
                "construct.point.vertex",
                json!({
                    "point": { "point": at },
                    "name": part_file::PIN1_POINT,
                }),
            )?;
        }
        SolidOp::DatumOpening {
            name,
            origin,
            u,
            normal,
            ..
        } => {
            let (plane_name, _) = resolve_opening_name(name, "datum_opening")?;
            let (x_dir, y_dir) = orthonormal_frame(*u, *normal, "datum_opening")?;
            exec(
                session,
                "construct.plane.offset",
                json!({
                    "base": {
                        "origin": origin,
                        "x_dir": x_dir,
                        "y_dir": y_dir,
                    },
                    "offset": 0.0,
                    "name": plane_name,
                }),
            )?;
        }
    }
    Ok(())
}

fn exec(session: &mut Session, command: &str, params: Value) -> Result<Value> {
    session.execute(command, &params).map_err(|e| Error::Engine {
        command: command.into(),
        message: e.to_string(),
    })
}

fn created_body_names(reply: &Value, fallback: &str) -> Vec<String> {
    let list: Vec<String> = reply
        .get("created_bodies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    if list.is_empty() {
        vec![fallback.to_owned()]
    } else {
        list
    }
}

fn assign_look(session: &mut Session, bodies: &[String], material: MaterialId) -> Result<()> {
    let appearance_name = part_file::appearance_name(material);
    let params = match look::definition(material) {
        Ok(def) => {
            let saved = look::saved(&def);
            let [r, g, b] = saved.srgb8;
            json!({
                "bodies": bodies,
                "name": appearance_name,
                "color": format!("#{r:02x}{g:02x}{b:02x}"),
                "opacity": 1.0,
                "pbr": {
                    "metallic": saved.metallic,
                    "roughness": saved.roughness,
                    "dielectric_ior": saved.ior,
                }
            })
        }
        Err(_) => json!({
            "bodies": bodies,
            "name": appearance_name,
            "color": "#808080",
            "opacity": 1.0,
        }),
    };
    exec(session, "appearance.assign", params)?;
    Ok(())
}

fn resolve_material(name: &str) -> Result<MaterialId> {
    part_file::material_of(name).ok_or_else(|| {
        Error::Invalid(format!(
            "part_file.material: unknown material '{}' (use a Sparksmith MaterialId in kebab-case, e.g. epoxy-mould, nickel-silver, gold, tin-matte)",
            name.chars().take(64).collect::<String>()
        ))
    })
}

fn resolve_marking_name(name: &str, ctx: &str) -> Result<(String, String)> {
    let trimmed = name.trim();
    let suffix = trimmed
        .strip_prefix(part_file::MARKING_PLANE)
        .unwrap_or(trimmed);
    let stem = suffix.replace('-', "_");
    if suffix.is_empty()
        || suffix.len() > 64
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !part_parameter_name_ok(&stem)
    {
        return Err(Error::Invalid(format!(
            "{ctx}.name: '{}' is not a valid marking plane name",
            name.chars().take(64).collect::<String>()
        )));
    }
    Ok((format!("{}{suffix}", part_file::MARKING_PLANE), stem))
}

fn resolve_opening_name(name: &str, ctx: &str) -> Result<(String, String)> {
    let trimmed = name.trim();
    let feature = if trimmed.is_empty() || trimmed == PART_FILE_OPENING {
        PART_FILE_OPENING.to_owned()
    } else if trimmed.starts_with(&format!("{PART_FILE_OPENING}-")) {
        trimmed.to_owned()
    } else {
        format!("{PART_FILE_OPENING}-{trimmed}")
    };
    let datum = DatumName::from_part_file(&feature, PART_FILE_OPENING).ok_or_else(|| {
        Error::Invalid(format!(
            "{ctx}.name: '{}' is not a valid opening datum name (lowercase letters, digits and '-')",
            name.chars().take(64).collect::<String>()
        ))
    })?;
    Ok((feature, datum.0))
}

fn check_label(s: &str, max_len: usize, field: &str) -> Result<()> {
    if s.trim().is_empty() || s.len() > max_len || s.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "part_file_author.{field}: must be 1..={max_len} printable characters"
        )));
    }
    Ok(())
}

fn check_coord(v: f64, field: &str) -> Result<()> {
    if !v.is_finite() || !(-MAX_COORD_MM..=MAX_COORD_MM).contains(&v) {
        return Err(Error::Invalid(format!(
            "part_file_author.{field}: coordinate {v} must be finite and within ±{MAX_COORD_MM} mm"
        )));
    }
    Ok(())
}

fn check_point3(p: [f64; 3], field: &str) -> Result<()> {
    for (i, v) in p.into_iter().enumerate() {
        check_coord(v, &format!("{field}[{i}]"))?;
    }
    Ok(())
}

fn check_pos_dim(v: f64, field: &str) -> Result<()> {
    if !v.is_finite() || v <= 0.0 || v > MAX_DIM_MM {
        return Err(Error::Invalid(format!(
            "part_file_author.{field}: dimension {v} must be finite and in (0, {MAX_DIM_MM}] mm"
        )));
    }
    Ok(())
}

fn validate_bool_targets(operation: BoolOp, targets: &[String], ctx: &str) -> Result<()> {
    match operation {
        BoolOp::New => {
            if !targets.is_empty() {
                return Err(Error::Invalid(format!(
                    "{ctx}.targets: targets must be empty when operation is 'new'"
                )));
            }
        }
        BoolOp::Join | BoolOp::Cut => {
            if targets.is_empty() || targets.len() > MAX_TARGETS {
                return Err(Error::Invalid(format!(
                    "{ctx}.targets: operation '{}' requires 1..={MAX_TARGETS} targets",
                    operation.as_str()
                )));
            }
            for t in targets {
                check_label(t, MAX_NAME_LEN, &format!("{ctx}.targets"))?;
            }
        }
    }
    Ok(())
}

fn validate_edges(edges: &[[f64; 3]], ctx: &str) -> Result<()> {
    if edges.is_empty() || edges.len() > MAX_EDGES {
        return Err(Error::Invalid(format!(
            "{ctx}.edges: {} edge picks given; expected 1..={MAX_EDGES}",
            edges.len()
        )));
    }
    for (i, e) in edges.iter().enumerate() {
        check_point3(*e, &format!("{ctx}.edges[{i}]"))?;
    }
    Ok(())
}

fn validate_polygon(points: &[[f64; 2]], ctx: &str) -> Result<()> {
    if points.len() < MIN_POLY_POINTS || points.len() > MAX_POLY_POINTS {
        return Err(Error::Invalid(format!(
            "{ctx}.points: {} vertices given; expected {MIN_POLY_POINTS}..={MAX_POLY_POINTS}",
            points.len()
        )));
    }
    for (i, [x, y]) in points.iter().enumerate() {
        check_coord(*x, &format!("{ctx}.points[{i}][0]"))?;
        check_coord(*y, &format!("{ctx}.points[{i}][1]"))?;
    }
    let mut area2 = 0.0_f64;
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        if dx * dx + dy * dy <= 1e-12 {
            return Err(Error::Invalid(format!(
                "{ctx}.points: consecutive vertices {i} and {} coincide",
                (i + 1) % points.len()
            )));
        }
        area2 += a[0] * b[1] - b[0] * a[1];
    }
    if area2.abs() <= 1e-9 {
        return Err(Error::Invalid(format!(
            "{ctx}.points: polygon has zero area"
        )));
    }
    Ok(())
}

fn normalize_vec3(v: [f64; 3], field: &str) -> Result<[f64; 3]> {
    if !v.iter().all(|c| c.is_finite()) {
        return Err(Error::Invalid(format!(
            "part_file_author.{field}: vector components must be finite"
        )));
    }
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if !len.is_finite() || len <= 1e-9 {
        return Err(Error::Invalid(format!(
            "part_file_author.{field}: vector must be non-zero"
        )));
    }
    Ok([v[0] / len, v[1] / len, v[2] / len])
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn orthonormal_frame(u: [f64; 3], normal: [f64; 3], ctx: &str) -> Result<([f64; 3], [f64; 3])> {
    let n = normalize_vec3(normal, &format!("{ctx}.normal"))?;
    let u_hat = normalize_vec3(u, &format!("{ctx}.u"))?;
    let y = normalize_vec3(cross(n, u_hat), &format!("{ctx}.u×normal"))?;
    let x = normalize_vec3(cross(y, n), &format!("{ctx}.x"))?;
    Ok((x, y))
}

#[cfg(test)]
#[path = "part_file_author_tests.rs"]
mod tests;
