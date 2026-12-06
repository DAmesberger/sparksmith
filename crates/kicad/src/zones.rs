//! Zones as copper fills and keepouts, through the one command engine.
//! A zone's definition (net, layers, outline, priority, clearance, least
//! width, pad connection, thermal relief, island removal) becomes a fill
//! per copper layer; its copper is then computed by our engine
//! (`fill.refill`), never taken from the file's stored fill (decision:
//! fills are recomputed). A rule area becomes a keepout.
use crate::board::{Board, PointNm, ZoneOverride};
use crate::import::{ImportError, Session};
use crate::items::{KZone, ZoneConnect};
use crate::report::{Case, Report};
use crate::translate::board_point;
use sparksmith_core::geometry::Point;
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
use sparksmith_core::library::{Outline, Segment};
use sparksmith_core::model::fill::{
    FillSettings, FillSpec, IslandRemoval, KeepoutLayers, KeepoutRules, KeepoutSpec,
    PadConnections, PadFillOverride,
};
use sparksmith_core::rules::{PadConnection, ThermalRelief};
use sparksmith_core::units::Nm;
use sparksmith_core::{CopperLayer, Id, Operation};
use std::collections::BTreeMap;

/// Spokes KiCad draws per thermal relief.
const SPOKES: u32 = 4;

fn mm(nm: crate::board::Nm) -> f64 {
    nm as f64 / 1e6
}

/// The copper layers a zone's layer names cover (`F&B.Cu` and `*.Cu`
/// included), in board order.
fn layers(board: &Board, zone: &KZone) -> Vec<CopperLayer> {
    board
        .copper
        .iter()
        .filter(|name| {
            zone.layers.iter().any(|l| {
                l == *name
                    || l == "*.Cu"
                    || (l == "F&B.Cu" && (name.as_str() == "F.Cu" || name.as_str() == "B.Cu"))
            })
        })
        .filter_map(|name| crate::routing::copper_layer(board, name))
        .collect()
}

/// The spoke angle of a round pad that states none: 45°.
pub(crate) fn round_pad_spoke_angle() -> sparksmith_core::units::Angle {
    sparksmith_core::units::Angle::normalized(45_000)
}

/// A KiCad footprint's or pad's zone override as our pad fill override.
/// `through_hole` says how "thermal for through-hole pads only" (3)
/// lands: thermal on a through-hole pad, not joined on another; `None`
/// leaves it to each pad.
pub(crate) fn pad_override(z: &ZoneOverride, through_hole: Option<bool>) -> PadFillOverride {
    let connection = match (z.connect, through_hole) {
        (Some(0), _) | (Some(3), Some(false)) => Some(PadConnection::None),
        (Some(1), _) | (Some(3), Some(true)) => Some(PadConnection::Thermal),
        (Some(2), _) => Some(PadConnection::Solid),
        _ => None,
    };
    PadFillOverride {
        connection,
        spoke_width: z.thermal_width.filter(|w| *w > 0).and_then(Nm::try_new),
        spoke_angle: z
            .thermal_angle
            .and_then(|a| sparksmith_core::units::Angle::from_degrees_f64_rounded(a).ok()),
        thermal_gap: z.thermal_gap.filter(|g| *g >= 0).and_then(Nm::try_new),
        clearance: z.clearance.filter(|c| *c > 0).and_then(Nm::try_new),
    }
}

/// A closed outline of straight segments through `ring` (our frame).
fn outline(ring: &[Point]) -> Option<Outline> {
    let (first, rest) = ring.split_first()?;
    if rest.len() < 2 {
        return None;
    }
    let mut segments: Vec<Segment> = rest.iter().map(|p| Segment::Line { to: *p }).collect();
    segments.push(Segment::Line { to: *first });
    Some(Outline {
        start: *first,
        segments,
    })
}

fn settings(zone: &KZone, report: &mut Report) -> FillSettings {
    let thermal = match (zone.thermal_gap, zone.thermal_bridge) {
        (Some(gap), Some(width)) => Some(ThermalRelief {
            spoke_width: mm(width),
            spoke_count: SPOKES,
            gap: mm(gap),
            angle_deg: 0.0,
        }),
        _ => None,
    };
    let (smd, through_hole) = match zone.connect {
        ZoneConnect::Thermal => (PadConnection::Thermal, PadConnection::Thermal),
        ZoneConnect::Solid => (PadConnection::Solid, PadConnection::Solid),
        ZoneConnect::None => (PadConnection::None, PadConnection::None),
        ZoneConnect::ThroughHoleOnly => (PadConnection::None, PadConnection::Thermal),
    };
    if zone.hatched {
        report.add(Case::ZoneHatched);
    }
    if zone.smoothing {
        report.add(Case::ZoneSmoothing);
    }
    FillSettings {
        clearance: zone.clearance.map(mm),
        width_min: zone.min_thickness.map(mm),
        thermal,
        connections: PadConnections {
            smd: Some(smd),
            through_hole: Some(through_hole),
            // Vias join their net's zones solidly.
            via: Some(PadConnection::Solid),
        },
        hatch: None,
        // KiCad's island removal: 0 always, 1 never, 2 below an area.
        islands: match zone.island_mode {
            Some(1) => IslandRemoval::Never,
            Some(2) => IslandRemoval::BelowArea(zone.island_area_min.unwrap_or(0.0)),
            _ => IslandRemoval::Unconnected,
        },
    }
}

/// Every zone as fills (one per copper layer) or a keepout, then the
/// fills computed by our engine.
pub(crate) fn fills(
    session: &mut Session<'_>,
    board: &Board,
    nets: &BTreeMap<u32, Id>,
    report: &mut Report,
) -> Result<(), ImportError> {
    if board.items.zones.is_empty() {
        return Ok(());
    }
    // Count lost placement restrictions per source area, even when its
    // geometry is refused or its outline splits into multiple keepouts.
    report.add_n(
        Case::FootprintRestrictionOmitted,
        board
            .items
            .zones
            .iter()
            .filter(|zone| matches!(zone.keepout, Some([.., true])))
            .count(),
    );
    if session.engine.project().rules.require().is_err() {
        report.add_n(Case::ZoneRefused, board.items.zones.len());
        return Ok(());
    }
    let p = |q: PointNm| board_point(board, q);
    let mut ops = Vec::new();
    for zone in &board.items.zones {
        if zone.arcs > 0 {
            report.add(Case::ZoneRefused);
            continue;
        }
        let outlines: Vec<Outline> = zone
            .outlines
            .iter()
            .filter_map(|ring| outline(&ring.iter().map(|q| p(*q)).collect::<Vec<_>>()))
            .collect();
        if outlines.is_empty() {
            report.add(Case::ZoneRefused);
            continue;
        }
        if outlines.len() > 1 {
            report.add(Case::ZonePolygons);
        }
        let layers = layers(board, zone);
        if let Some([tracks, vias, pads, pour, footprints]) = zone.keepout {
            for outline in outlines {
                ops.push(Operation::Fill(FillCommand::AddKeepout {
                    keepout: Box::new(KeepoutSpec {
                        name: String::new(),
                        outline,
                        layers: KeepoutLayers::Only(layers.clone()),
                        forbid: KeepoutRules {
                            fills: pour,
                            tracks,
                            vias,
                            pads,
                        },
                    }),
                }));
                if !footprints {
                    report.add(Case::Keepout);
                }
            }
            continue;
        }
        let net = match zone.net {
            0 => None,
            n => match nets.get(&n) {
                Some(id) => Some(*id),
                None => {
                    report.add(Case::ZoneRefused);
                    continue;
                }
            },
        };
        let settings = settings(zone, report);
        for layer in &layers {
            for outline in &outlines {
                ops.push(Operation::Fill(FillCommand::Add {
                    fill: Box::new(FillSpec {
                        name: String::new(),
                        net,
                        layer: *layer,
                        region: Default::default(),
                        outline: outline.clone(),
                        priority: zone.priority,
                        settings,
                    }),
                }));
                report.add(Case::Zone);
            }
        }
    }
    session.batches("fill.add", ops)?;
    session.apply(
        "fill.refill",
        Operation::Fill(FillCommand::Refill {
            target: RefillTarget::All,
        }),
    )?;
    report.counts.fills = session.engine.project().fills.len();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_sided_back_copper_zone_lands_on_bottom() {
        let board = Board {
            copper: vec!["B.Cu".to_owned()],
            ..Board::default()
        };
        let zone = |layer: &str| KZone {
            net: 1,
            layers: vec![layer.to_owned()],
            priority: 0,
            connect: crate::items::ZoneConnect::Thermal,
            clearance: None,
            min_thickness: None,
            thermal_gap: None,
            thermal_bridge: None,
            island_mode: None,
            island_area_min: None,
            hatched: false,
            smoothing: false,
            keepout: None,
            outlines: Vec::new(),
            filled: 0,
            arcs: 0,
        };
        assert_eq!(layers(&board, &zone("B.Cu")), vec![CopperLayer::Bottom]);
        assert_eq!(layers(&board, &zone("F&B.Cu")), vec![CopperLayer::Bottom]);
        assert!(layers(&board, &zone("F.Cu")).is_empty());
    }
}
