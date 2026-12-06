//! A Gerber X2 file writer, from Ucamco's public Gerber Layer Format
//! Specification: millimetres in the 4.6 coordinate format, absolute
//! coordinates, multi-quadrant arcs, standard and macro apertures defined
//! once each before the image, attributes (`%TF`, `%TA`, `%TO`) and regions.
//!
//! The writer is deterministic: apertures and macros are numbered in the
//! order they are first used, and numbers are written in one canonical
//! form (no exponent, trailing zeros trimmed).
use super::MAX_FILE_BYTES;
use crate::diagnostics::{Error, Result};
use crate::geometry::Point;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Decimal places of coordinates: 6 (1 nm), the format's finest.
pub const DECIMALS: u32 = 6;
/// Coordinates are below this many mm in magnitude (4 integer digits).
pub const COORDINATE_LIMIT_MM: f64 = 9999.0;
const SCALE: f64 = 1e6;
/// The first aperture number the specification allows.
const FIRST_D: u32 = 10;

/// A coordinate in format units (nm), refusing values the format cannot
/// carry.
pub fn units(mm: f64) -> Result<i64> {
    if !(mm.is_finite() && mm.abs() < COORDINATE_LIMIT_MM) {
        return Err(Error::Invalid(format!(
            "fabrication.coordinate: {mm} mm is outside the Gerber coordinate range"
        )));
    }
    // Bounded above: |mm| < 10^4, so |mm·10^6| < 10^10.
    Ok((mm * SCALE).round() as i64)
}

/// A decimal number in canonical form: at most 6 decimals, trailing zeros
/// and a trailing point trimmed, `-0` written as `0`.
pub fn number(v: f64) -> String {
    let mut s = format!("{:.6}", v);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" { "0".into() } else { s }
}

/// Escape an attribute field value: characters outside printable ASCII
/// and the reserved `%`, `*`, `,` and `\` become `\uXXXX`
/// (UTF-16 code units).
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii_graphic() && !matches!(c, '%' | '*' | ',' | '\\') || c == ' ' {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for unit in c.encode_utf16(&mut buf) {
                let _ = write!(out, "\\u{unit:04X}");
            }
        }
    }
    out
}

/// An aperture shape. Standard sizes are kept in format units so equal
/// apertures share one number.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Aperture {
    /// Diameter.
    Circle(i64),
    /// Width and height.
    Rect(i64, i64),
    /// Width and height; the short axis is the round one.
    Obround(i64, i64),
    /// A macro: its primitive lines (without `%AM…` and the final `%`).
    Macro(String),
}

impl Aperture {
    pub fn circle(diameter_mm: f64) -> Result<Self> {
        Ok(Self::Circle(units(diameter_mm.max(0.0))?))
    }
    fn definition(&self, macros: &BTreeMap<String, String>) -> String {
        let mm = |u: i64| number(u as f64 / SCALE);
        match self {
            Self::Circle(d) => format!("C,{}", mm(*d)),
            Self::Rect(w, h) => format!("R,{}X{}", mm(*w), mm(*h)),
            Self::Obround(w, h) => format!("O,{}X{}", mm(*w), mm(*h)),
            Self::Macro(body) => macros.get(body).cloned().unwrap_or_default(),
        }
    }
}

/// One piece of a path or region contour, ending at `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seg {
    Line(Point),
    /// A circular arc about `center`, counter-clockwise when `ccw`. `full`
    /// explicitly marks a 360° circle so a near-zero degenerate arc that
    /// quantizes onto its start point is never mistaken for a full circle.
    Arc {
        to: Point,
        center: Point,
        ccw: bool,
        full: bool,
    },
}

impl Seg {
    pub fn to(&self) -> Point {
        match *self {
            Self::Line(to) | Self::Arc { to, .. } => to,
        }
    }
}

/// How far an arc about `center` turns from `from` to `to`, radians.
/// Returns `0.0` when float noise on nearly-coincident endpoints would wrap
/// a tiny negative angle around to `TAU`.
fn sweep(from: Point, to: Point, center: Point, ccw: bool) -> f64 {
    let at = |p: Point| (p[1] - center[1]).atan2(p[0] - center[0]);
    let turn = at(to) - at(from);
    let raw = if ccw { turn } else { -turn };
    if raw.abs() < 1e-12 {
        return 0.0;
    }
    raw.rem_euclid(std::f64::consts::TAU)
}

/// One Gerber file being written.
pub struct Writer {
    header: String,
    body: String,
    /// Aperture (with its function) to number, in first-use order.
    apertures: Vec<(Aperture, Option<String>, u32)>,
    /// Macro primitive text to macro name.
    macros: BTreeMap<String, String>,
    macro_order: Vec<String>,
    next_d: u32,
    current: Option<u32>,
    at: Option<(i64, i64)>,
    dark: bool,
    object: Vec<(String, String)>,
    /// 1 linear, 2 clockwise, 3 counter-clockwise.
    mode: u8,
}

impl Writer {
    /// A file with these file attributes (`("FileFunction", "Copper,L1,Top")`),
    /// written in order after the format statements.
    pub fn new(attributes: &[(&str, String)]) -> Self {
        let mut header = String::new();
        for (name, value) in attributes {
            if value.is_empty() {
                let _ = writeln!(header, "%TF.{name}*%");
            } else {
                let _ = writeln!(header, "%TF.{name},{value}*%");
            }
        }
        Self {
            header,
            body: String::new(),
            apertures: Vec::new(),
            macros: BTreeMap::new(),
            macro_order: Vec::new(),
            next_d: FIRST_D,
            current: None,
            at: None,
            dark: true,
            object: Vec::new(),
            mode: 0,
        }
    }

    /// The number of `aperture` with aperture function `function` (an X2
    /// `.AperFunction` value such as `SMDPad,CuDef`), defining it on first
    /// use.
    pub fn aperture(&mut self, aperture: Aperture, function: Option<&str>) -> u32 {
        let function = function.map(str::to_string);
        if let Some((_, _, d)) = self
            .apertures
            .iter()
            .find(|(a, f, _)| *a == aperture && *f == function)
        {
            return *d;
        }
        if let Aperture::Macro(body) = &aperture
            && !self.macros.contains_key(body)
        {
            let name = format!("M{}", self.macros.len());
            self.macros.insert(body.clone(), name);
            self.macro_order.push(body.clone());
        }
        let d = self.next_d;
        self.next_d = self.next_d.saturating_add(1);
        self.apertures.push((aperture, function, d));
        d
    }

    /// Set the object attributes of the objects that follow (`("N", net)`,
    /// `("P", "U1,3")`, `("C", "U1")`), values escaped by the caller.
    pub fn object(&mut self, attributes: &[(&str, String)]) {
        let wanted: Vec<(String, String)> = attributes
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        if wanted == self.object {
            return;
        }
        if !self.object.is_empty() {
            self.body.push_str("%TD*%\n");
        }
        for (k, v) in &wanted {
            let _ = writeln!(self.body, "%TO.{k},{v}*%");
        }
        self.object = wanted;
    }

    /// Dark (adds) or clear (erases what was drawn before) polarity.
    pub fn polarity(&mut self, dark: bool) {
        if dark != self.dark {
            self.body
                .push_str(if dark { "%LPD*%\n" } else { "%LPC*%\n" });
            self.dark = dark;
        }
    }

    fn select(&mut self, d: u32) {
        if self.current != Some(d) {
            let _ = writeln!(self.body, "D{d}*");
            self.current = Some(d);
        }
    }

    fn set_mode(&mut self, mode: u8) {
        if self.mode != mode {
            let _ = writeln!(self.body, "G0{mode}*");
            self.mode = mode;
        }
    }

    /// `X…Y…` for a move to `p`, leaving out an unchanged coordinate.
    fn xy(&mut self, p: Point) -> Result<String> {
        let (x, y) = (units(p[0])?, units(p[1])?);
        let mut s = String::new();
        match self.at {
            Some((ax, ay)) => {
                if ax != x {
                    let _ = write!(s, "X{x}");
                }
                if ay != y {
                    let _ = write!(s, "Y{y}");
                }
            }
            None => {
                let _ = write!(s, "X{x}Y{y}");
            }
        }
        self.at = Some((x, y));
        Ok(s)
    }

    fn check_size(&self) -> Result<()> {
        if self.body.len() > MAX_FILE_BYTES {
            return Err(Error::Limit(
                "fabrication.too_large: a Gerber layer exceeds the file bound".into(),
            ));
        }
        Ok(())
    }

    /// Flash aperture `d` at `at`.
    pub fn flash(&mut self, d: u32, at: Point) -> Result<()> {
        self.select(d);
        let xy = self.xy(at)?;
        let _ = writeln!(self.body, "{xy}D03*");
        self.check_size()
    }

    fn move_to(&mut self, p: Point) -> Result<()> {
        let (x, y) = (units(p[0])?, units(p[1])?);
        if self.at != Some((x, y)) {
            let xy = self.xy(p)?;
            let _ = writeln!(self.body, "{xy}D02*");
        }
        Ok(())
    }

    /// Draws `segs` from `start`; whether anything was drawn.
    fn segments(&mut self, start: Point, segs: &[Seg]) -> Result<bool> {
        let mut from = start;
        let mut drawn = false;
        for seg in segs {
            let begun = std::mem::replace(&mut from, seg.to());
            match *seg {
                // An arc that is not explicitly a full 360° circle and quantizes
                // onto its start point would be read by Gerber as a full circle;
                // skip it unless its actual sweep is at least a half-turn.
                Seg::Arc {
                    to,
                    center,
                    ccw,
                    full: false,
                } if self.at == Some((units(to[0])?, units(to[1])?))
                    && sweep(begun, to, center, ccw) < std::f64::consts::PI =>
                {
                    continue;
                }
                Seg::Line(to) => {
                    self.set_mode(1);
                    let xy = self.xy(to)?;
                    // A zero-length draw still marks the aperture there.
                    let xy = if xy.is_empty() { self.here()? } else { xy };
                    let _ = writeln!(self.body, "{xy}D01*");
                }
                Seg::Arc {
                    to, center, ccw, ..
                } => {
                    let Some((sx, sy)) = self.at else {
                        return Err(Error::Invalid(
                            "fabrication.arc: an arc needs a start point".into(),
                        ));
                    };
                    self.set_mode(if ccw { 3 } else { 2 });
                    let (cx, cy) = (units(center[0])?, units(center[1])?);
                    let xy = self.xy(to)?;
                    let xy = if xy.is_empty() { self.here()? } else { xy };
                    let _ = writeln!(self.body, "{xy}I{}J{}D01*", cx - sx, cy - sy);
                }
            }
            drawn = true;
        }
        self.check_size()?;
        Ok(drawn)
    }

    /// The full `X…Y…` of the current point.
    fn here(&self) -> Result<String> {
        let Some((x, y)) = self.at else {
            return Err(Error::Invalid("fabrication.draw: no current point".into()));
        };
        Ok(format!("X{x}Y{y}"))
    }

    /// Stroke a path from `start` with aperture `d` (a circle for round
    /// ends and joins).
    pub fn stroke(&mut self, d: u32, start: Point, segs: &[Seg]) -> Result<()> {
        self.select(d);
        self.move_to(start)?;
        // A path of no length (no segment, or only arcs too short to draw)
        // is the pen's dot.
        if !self.segments(start, segs)? {
            self.set_mode(1);
            let xy = self.here()?;
            let _ = writeln!(self.body, "{xy}D01*");
        }
        self.check_size()
    }

    /// A region of one closed contour from `start` (the last segment must
    /// end at `start`), carrying aperture function `function`.
    pub fn region(&mut self, function: Option<&str>, start: Point, segs: &[Seg]) -> Result<()> {
        if let Some(f) = function {
            let _ = writeln!(self.body, "%TA.AperFunction,{f}*%");
        }
        self.body.push_str("G36*\n");
        // A contour starts with a move inside the region statement.
        let (x, y) = (units(start[0])?, units(start[1])?);
        self.at = Some((x, y));
        let _ = writeln!(self.body, "X{x}Y{y}D02*");
        self.segments(start, segs)?;
        self.body.push_str("G37*\n");
        if function.is_some() {
            self.body.push_str("%TD.AperFunction*%\n");
        }
        Ok(())
    }

    /// The complete file.
    pub fn finish(self) -> Result<Vec<u8>> {
        let mut out = String::with_capacity(self.body.len() + 4096);
        out.push_str("%FSLAX46Y46*%\n%MOMM*%\n");
        out.push_str(&self.header);
        out.push_str("G75*\n");
        for body in &self.macro_order {
            if let Some(name) = self.macros.get(body) {
                let _ = write!(out, "%AM{name}*\n{body}%\n");
            }
        }
        let mut function: Option<&String> = None;
        for (aperture, f, d) in &self.apertures {
            if f.as_ref() != function {
                match f {
                    Some(f) => {
                        let _ = writeln!(out, "%TA.AperFunction,{f}*%");
                    }
                    None => out.push_str("%TD.AperFunction*%\n"),
                }
                function = f.as_ref();
            }
            let _ = writeln!(out, "%ADD{d}{}*%", aperture.definition(&self.macros));
        }
        if function.is_some() {
            out.push_str("%TD.AperFunction*%\n");
        }
        out.push_str(&self.body);
        if !self.object.is_empty() {
            out.push_str("%TD*%\n");
        }
        out.push_str("M02*\n");
        if out.len() > MAX_FILE_BYTES {
            return Err(Error::Limit(
                "fabrication.too_large: a Gerber layer exceeds the file bound".into(),
            ));
        }
        Ok(out.into_bytes())
    }
}

/// The macro text of a primitive list: each primitive `code,params…*` on
/// its own line.
pub fn macro_body(primitives: &[Vec<f64>]) -> String {
    let mut s = String::new();
    for p in primitives {
        let fields: Vec<String> = p.iter().map(|v| number(*v)).collect();
        let _ = writeln!(s, "{}*", fields.join(","));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_coordinates_are_canonical() -> Result<()> {
        assert_eq!(number(1.25), "1.25");
        assert_eq!(number(2.0), "2");
        assert_eq!(number(-0.0000001), "0");
        assert_eq!(number(0.1234567), "0.123457");
        assert_eq!(units(12.3456789)?, 12_345_679);
        assert_eq!(units(-0.5)?, -500_000);
        assert!(units(10_000.0).is_err());
        assert!(units(f64::NAN).is_err());
        Ok(())
    }

    #[test]
    fn attribute_values_escape_reserved_characters() {
        assert_eq!(escape("GND"), "GND");
        assert_eq!(escape("A,B*C%"), "A\\u002CB\\u002AC\\u0025");
        assert_eq!(escape("Ω"), "\\u03A9");
        assert_eq!(escape("N 1"), "N 1");
    }

    #[test]
    fn apertures_are_defined_once_in_first_use_order_with_their_function() -> Result<()> {
        let mut w = Writer::new(&[("FileFunction", "Copper,L1,Top".into())]);
        let a = w.aperture(Aperture::circle(0.6)?, Some("ViaPad"));
        let b = w.aperture(Aperture::Rect(1_000_000, 500_000), Some("SMDPad,CuDef"));
        let again = w.aperture(Aperture::circle(0.6)?, Some("ViaPad"));
        let other = w.aperture(Aperture::circle(0.6)?, Some("Conductor"));
        assert_eq!((a, b, again, other), (10, 11, 10, 12));
        w.object(&[("N", "GND".into())]);
        w.flash(a, [1.0, 2.0])?;
        w.flash(a, [1.0, 3.0])?;
        w.stroke(other, [0.0, 0.0], &[Seg::Line([5.0, 0.0])])?;
        let text = String::from_utf8(w.finish()?).map_err(|e| Error::Invalid(e.to_string()))?;
        let expected = "%FSLAX46Y46*%\n%MOMM*%\n%TF.FileFunction,Copper,L1,Top*%\nG75*\n\
%TA.AperFunction,ViaPad*%\n%ADD10C,0.6*%\n%TA.AperFunction,SMDPad,CuDef*%\n%ADD11R,1X0.5*%\n\
%TA.AperFunction,Conductor*%\n%ADD12C,0.6*%\n%TD.AperFunction*%\n\
%TO.N,GND*%\nD10*\nX1000000Y2000000D03*\nY3000000D03*\nD12*\nX0Y0D02*\nG01*\nX5000000D01*\n%TD*%\nM02*\n";
        assert_eq!(text, expected);
        Ok(())
    }

    /// A stroke that is one arc shorter than the 1 nm step keeps its pen's
    /// dot: neither the full circle the format would read, nor nothing.
    #[test]
    fn a_stroke_shorter_than_the_format_is_a_dot() -> Result<()> {
        let mut w = Writer::new(&[]);
        let d = w.aperture(Aperture::circle(0.15)?, None);
        w.stroke(
            d,
            [1.0, 2.0],
            &[Seg::Arc {
                to: [1.0, 2.0 + 2e-7],
                center: [0.0, 2.0],
                ccw: true,
                full: false,
            }],
        )?;
        let text = String::from_utf8(w.finish()?).map_err(|e| Error::Invalid(e.to_string()))?;
        assert!(
            text.contains("X1000000Y2000000D02*\nG01*\nX1000000Y2000000D01*\n"),
            "{text}"
        );
        assert!(!text.contains("G03*"), "{text}");
        Ok(())
    }

    #[test]
    fn regions_and_arcs_carry_offsets_from_the_start() -> Result<()> {
        let mut w = Writer::new(&[]);
        w.region(
            Some("Conductor"),
            [0.0, 0.0],
            &[
                Seg::Line([2.0, 0.0]),
                Seg::Arc {
                    to: [2.0, 2.0],
                    center: [2.0, 1.0],
                    ccw: true,
                    full: false,
                },
                Seg::Line([0.0, 0.0]),
            ],
        )?;
        let text = String::from_utf8(w.finish()?).map_err(|e| Error::Invalid(e.to_string()))?;
        assert!(text.contains(
            "%TA.AperFunction,Conductor*%\nG36*\nX0Y0D02*\nG01*\nX2000000D01*\nG03*\nY2000000I0J1000000D01*\nG01*\nX0Y0D01*\nG37*\n%TD.AperFunction*%\n"
        ), "{text}");
        Ok(())
    }

    /// Regression for H19: sub-1e-12 rad negative float noise on a tiny non-full
    /// CCW arc must not wrap `sweep` to `TAU` and emit a full 360° circle, while
    /// an explicit `full: true` circle always emits `G03*`.
    #[test]
    fn degenerate_arc_with_negative_float_noise_is_not_plotted_as_full_circle() -> Result<()> {
        let mut w = Writer::new(&[]);
        let d = w.aperture(Aperture::circle(0.15)?, None);
        w.stroke(
            d,
            [1.0, 2.0],
            &[Seg::Arc {
                to: [1.0, 2.0 - 1e-13],
                center: [0.0, 2.0],
                ccw: true,
                full: false,
            }],
        )?;
        let text = String::from_utf8(w.finish()?).map_err(|e| Error::Invalid(e.to_string()))?;
        assert!(
            !text.contains("G03*"),
            "degenerate arc with negative float noise must not plot a full circle: {text}"
        );

        let mut circle = Writer::new(&[]);
        let d = circle.aperture(Aperture::circle(0.15)?, None);
        circle.stroke(
            d,
            [1.0, 2.0],
            &[Seg::Arc {
                to: [1.0, 2.0],
                center: [0.0, 2.0],
                ccw: true,
                full: true,
            }],
        )?;
        let circle_text =
            String::from_utf8(circle.finish()?).map_err(|e| Error::Invalid(e.to_string()))?;
        assert!(
            circle_text.contains("G03*"),
            "explicit full circle must still emit G03*: {circle_text}"
        );
        Ok(())
    }
}
