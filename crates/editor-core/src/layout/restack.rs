//! Stackup changes: `layout.set_stackup` and `layout.edit_stackup` share
//! this one path. A copper layer's identity is its name (`Inner(2)` is the
//! second foil below the top), so a stackup that gains or loses layers
//! renames the foils below the change. An edit says explicitly where the
//! copper of each old layer goes ([`LayerMove`]); every track, fill,
//! keepout and blind-via end on a moved layer moves with it, all at once,
//! so swaps work. Copper left on a layer the new stackup lacks refuses the
//! whole edit, naming the layer and what it still carries; nothing is
//! deleted implicitly.
//!
//! [`StackupDraft`] is the editing model the desktop stackup editor (and
//! any other client) builds an edit with: it tracks which old layer each
//! foil came from, so the moves follow from the edits.
use super::{Error, Result};
use crate::model::fill::KeepoutLayers;
use crate::model::{
    CopperLayer, DielectricKind, MAX_COPPER_LAYERS, Project, Stackup, StackupPresets,
};
use crate::rules::ClassLayer;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Move the copper of layer `from` of the current stackup to layer `to` of
/// the new one.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LayerMove {
    pub from: CopperLayer,
    pub to: CopperLayer,
}

/// A new stackup and where the copper of the old layers goes. Layers no
/// move names keep their name, except the `removed` ones: old layers no
/// foil of the new stackup continues, whose copper refuses the edit unless
/// a move sends it elsewhere (a removed layer's name may now belong to a
/// foil from below it).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StackupEdit {
    pub stackup: Stackup,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<LayerMove>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<CopperLayer>,
}

/// Replace the stackup and move copper between layers, as the caller's one
/// step. A picked fabricator's name stays only with the layers it was picked
/// with. Refused, changing nothing the caller keeps, when the stackup
/// breaks its rules, a move names a layer either stackup lacks or names a
/// layer twice, or copper would be left on a layer the new stackup lacks.
pub(super) fn apply(project: &mut Project, edit: StackupEdit) -> Result<()> {
    let StackupEdit {
        stackup,
        moves,
        removed,
    } = edit;
    let stackup = stackup.keeping_unstated(&project.stackup);
    stackup.check()?;
    check_outer_copper(project, &stackup)?;
    let map = move_map(&project.stackup, &stackup, &moves)?;
    if removed.len() > MAX_COPPER_LAYERS {
        return Err(Error::Invalid(format!(
            "a stackup edit removes at most {MAX_COPPER_LAYERS} layers"
        )));
    }
    if let Some(layer) = removed.iter().find(|l| !project.stackup.has(**l)) {
        return Err(Error::Invalid(format!(
            "the board has no {} layer to remove",
            layer.name()
        )));
    }
    // The new layer of copper on `layer`; `Err` names the old layer whose
    // copper has nowhere to go.
    let to = |layer: CopperLayer| match map.get(&layer) {
        Some(to) => Ok(*to),
        None if removed.contains(&layer) || !stackup.has(layer) => Err(layer),
        None => Ok(layer),
    };
    let mut left = BTreeMap::<CopperLayer, Carried>::new();
    for track in &mut project.tracks {
        match to(track.layer) {
            Ok(layer) => track.layer = layer,
            Err(layer) => left.entry(layer).or_default().tracks += 1,
        }
    }
    for fill in &mut project.fills {
        match to(fill.layer) {
            Ok(layer) => fill.layer = layer,
            Err(layer) => left.entry(layer).or_default().fills += 1,
        }
    }
    for keepout in &mut project.keepouts {
        if let KeepoutLayers::Only(layers) = &mut keepout.layers {
            for layer in layers.iter_mut() {
                match to(*layer) {
                    Ok(moved) => *layer = moved,
                    Err(gone) => left.entry(gone).or_default().keepouts += 1,
                }
            }
            layers.sort();
            layers.dedup();
        }
    }
    for via in &mut project.vias {
        if let Some([from, end]) = via.span.endpoints_mut() {
            for layer in [from, end] {
                match to(*layer) {
                    Ok(moved) => *layer = moved,
                    Err(gone) => left.entry(gone).or_default().vias += 1,
                }
            }
        }
    }
    if let Some((layer, carried)) = left.into_iter().next() {
        return Err(Error::Conflict(format!(
            "{} still carries {}; move or delete it first",
            layer.name(),
            carried.describe()
        )));
    }
    // A class that names a layer keeps naming it, whatever lies there now:
    // [`super::via_class`] tells it.
    for class in &mut project.rules.net_classes {
        for named in class.layers.iter().flatten() {
            let moved = project
                .stackup
                .layers()
                .into_iter()
                .any(|l| ClassLayer::from(l) == *named && to(l) != Ok(l));
            if moved && !class.moved_layers.contains(named) {
                class.moved_layers.push(*named);
            }
        }
    }
    project.stackup = stackup;
    Ok(())
}

/// What a rules change does to the board's outer copper foils
/// ([`reconcile_rules`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foils {
    /// The foils follow the profile's copper weight: a rules edit and its
    /// preview, where the stackup changes with the choice.
    Follow,
    /// The foils stay as designed and the profile's copper weight must
    /// order them: a production snapshot, which never changes the board it
    /// releases.
    Keep,
}

/// The one reconciliation of a board with rules that changed, shared by a
/// rules edit, its preview and the production snapshot
/// ([`crate::fabrication::ProductionSnapshot`]): the profile's colour option
/// follows the board's solder mask colour, and the outer foils follow the
/// profile's copper weight ([`Foils::Follow`]) or must already be the ones
/// it orders ([`Foils::Keep`], refused with `stackup.outer_copper`).
/// Returns the before and after top foil (nm) when they changed.
pub fn reconcile_rules(
    project: &mut Project,
    foils: Foils,
) -> Result<Option<(crate::units::Nm, crate::units::Nm)>> {
    super::mask_colour::follow(&mut project.rules, project.fabrication.mask_colour)?;
    match foils {
        Foils::Follow => follow_outer_copper(project),
        Foils::Keep => {
            check_outer_copper(project, &project.stackup)?;
            Ok(None)
        }
    }
}

/// The stackup's outer foils follow the fab profile's copper weight
/// (`FabChoice::outer_copper_nm`) after a rules change; the before and
/// after top foil in nm when they changed. A stackup edit cannot depart
/// from the choice (`stackup.outer_copper`).
fn follow_outer_copper(
    project: &mut Project,
) -> Result<Option<(crate::units::Nm, crate::units::Nm)>> {
    let Some(nm) = project
        .rules
        .profile
        .as_ref()
        .and_then(|p| p.outer_copper_nm())
    else {
        return Ok(None);
    };
    if project.stackup.outer_copper_is_nm(nm) {
        return Ok(None);
    }
    let from = project
        .stackup
        .outer_copper_nm()
        .map_or(crate::units::Nm::ZERO, |(top, _)| top);
    project.stackup = project.stackup.with_outer_copper_nm(nm)?;
    Ok(Some((from, nm)))
}

/// The outer foils stay those the fab profile's copper weight orders
/// (`FabChoice::outer_copper_um`): a stackup edit that changes them is
/// refused, naming the option to choose instead (`rules.set_fab_options`
/// sets the foils with the choice).
pub(crate) fn check_outer_copper(project: &Project, stackup: &Stackup) -> Result<()> {
    let Some(profile) = &project.rules.profile else {
        return Ok(());
    };
    let (Some(um), Some(option)) = (profile.outer_copper_um(), profile.copper_option()) else {
        return Ok(());
    };
    if stackup.outer_copper_is(um) {
        return Ok(());
    }
    Err(Error::Conflict(format!(
        "stackup.outer_copper: the fab profile's {} is {}, so the top and bottom copper stay \
         {} µm; choose another {} in Design rules to change them",
        option.name.to_lowercase(),
        profile.choice_name(&option.id),
        um,
        option.name.to_lowercase(),
    )))
}

/// The moves as a map, checked: each `from` a layer of `old`, each `to` a
/// layer of `new`, no `from` twice.
fn move_map(
    old: &Stackup,
    new: &Stackup,
    moves: &[LayerMove],
) -> Result<BTreeMap<CopperLayer, CopperLayer>> {
    if moves.len() > MAX_COPPER_LAYERS {
        return Err(Error::Invalid(format!(
            "a stackup edit moves at most {MAX_COPPER_LAYERS} layers"
        )));
    }
    let mut map = BTreeMap::new();
    for m in moves {
        if !old.has(m.from) {
            return Err(Error::Invalid(format!(
                "the board has no {} layer to move copper from",
                m.from.name()
            )));
        }
        if !new.has(m.to) {
            return Err(Error::Invalid(format!(
                "the new stackup has no {} layer to move copper to",
                m.to.name()
            )));
        }
        if map.insert(m.from, m.to).is_some() {
            return Err(Error::Invalid(format!(
                "the edit moves {} copper twice",
                m.from.name()
            )));
        }
    }
    Ok(map)
}

/// What a layer still carries.
#[derive(Default)]
struct Carried {
    tracks: usize,
    fills: usize,
    keepouts: usize,
    vias: usize,
}

impl Carried {
    fn describe(&self) -> String {
        let part = |n: usize, one: &str, many: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {many}")),
        };
        [
            part(self.tracks, "track", "tracks"),
            part(self.fills, "fill", "fills"),
            part(self.keepouts, "keepout", "keepouts"),
            part(self.vias, "via", "vias"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// One row of a stackup draft: a foil or the dielectric below it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DraftRow {
    Foil(usize),
    Dielectric(usize),
}

/// A stackup being edited, with the old layer each foil came from
/// (`None`: added in this edit). [`StackupDraft::edit`] turns it into the
/// one `layout.edit_stackup` that applies it. Every operation keeps the
/// draft's shape (one dielectric between neighbouring foils) and refuses,
/// changing nothing, what the rules could never accept; the count and
/// value rules are [`Stackup::check`]'s, shown while editing.
#[derive(Clone, Debug, PartialEq)]
pub struct StackupDraft {
    pub stackup: Stackup,
    origin: Vec<Option<CopperLayer>>,
    old: Stackup,
}

impl StackupDraft {
    /// A draft of the board's stackup, unchanged.
    pub fn of(stackup: &Stackup) -> Self {
        Self {
            stackup: stackup.clone(),
            origin: stackup.layers().into_iter().map(Some).collect(),
            old: stackup.clone(),
        }
    }

    /// The old layer foil `index` came from.
    pub fn origin(&self, index: usize) -> Option<CopperLayer> {
        self.origin.get(index).copied().flatten()
    }

    /// The preset of `count` layers with the draft's outer foils: a preset
    /// sets the layers and dielectrics, not the outer copper weight, which
    /// the board keeps (the fab profile's copper weight sets it, and a
    /// stackup edit may not leave it).
    pub fn preset(&self, presets: &StackupPresets, count: usize) -> Result<Stackup> {
        let mut preset = presets.preset(count)?;
        if let Some((top, bottom)) = self.stackup.outer_copper_nm() {
            if let Some(foil) = preset.copper.first_mut() {
                foil.thickness_nm = top;
            }
            if let Some(foil) = preset.copper.last_mut() {
                foil.thickness_nm = bottom;
            }
        }
        Ok(preset)
    }

    /// Replace the draft's layers with a preset ([`StackupDraft::preset`]);
    /// foils keep their origin by position from the top while both have
    /// them, and the bottom foil stays the bottom.
    pub fn use_preset(&mut self, presets: &StackupPresets, count: usize) -> Result<()> {
        let preset = self.preset(presets, count)?;
        let old = self.origin.clone();
        let n = preset.copper.len();
        self.origin = (0..n)
            .map(|i| {
                if i + 1 == n {
                    old.last().copied().flatten()
                } else if i + 1 < old.len() {
                    old.get(i).copied().flatten()
                } else {
                    None
                }
            })
            .collect();
        self.stackup = Stackup {
            barrel_plating: self.stackup.barrel_plating.clone(),
            mask_top: self.stackup.mask_top,
            mask_bottom: self.stackup.mask_bottom,
            mask_nm: self.stackup.mask_nm,
            mask_laminate_nm: self.stackup.mask_laminate_nm,
            silkscreen_top: self.stackup.silkscreen_top,
            silkscreen_bottom: self.stackup.silkscreen_bottom,
            dk_estimates: self.stackup.dk_estimates.clone(),
            ..preset
        };
        Ok(())
    }

    /// Replace the draft's stackup with `next`, a build made elsewhere (a
    /// fabricator's). Foils keep their origin by position from the top while
    /// both have them, and the bottom foil stays the bottom, as for a preset;
    /// a kept foil keeps its plane mark.
    pub fn use_stackup(&mut self, mut next: Stackup) {
        let old = self.origin.clone();
        let planes: BTreeMap<CopperLayer, bool> = self
            .origin
            .iter()
            .zip(&self.stackup.copper)
            .filter_map(|(origin, foil)| origin.map(|o| (o, foil.plane)))
            .collect();
        let n = next.copper.len();
        self.origin = (0..n)
            .map(|i| {
                if i + 1 == n {
                    old.last().copied().flatten()
                } else if i + 1 < old.len() {
                    old.get(i).copied().flatten()
                } else {
                    None
                }
            })
            .collect();
        for (foil, origin) in next.copper.iter_mut().zip(&self.origin) {
            if let Some(plane) = origin.and_then(|o| planes.get(&o)) {
                foil.plane = *plane;
            }
        }
        self.stackup = next;
    }

    /// Add one inner foil above the bottom foil, with a dielectric of
    /// `kind` above it, both as `presets` add them.
    pub fn add_layer(&mut self, presets: &StackupPresets, kind: DielectricKind) -> Result<()> {
        let count = self.stackup.copper.len();
        if count >= MAX_COPPER_LAYERS {
            return Err(Error::Invalid(format!(
                "a stackup has at most {MAX_COPPER_LAYERS} copper layers"
            )));
        }
        let dielectric = presets.added(kind);
        let at = count.saturating_sub(1);
        self.stackup.copper.insert(at, presets.foil());
        self.origin.insert(at, None);
        // Dielectric `at - 1` lay above the bottom foil; the new one goes
        // between it and the new foil.
        self.stackup
            .dielectrics
            .insert(at.saturating_sub(1), dielectric);
        Ok(())
    }

    /// Add two inner foils above the bottom foil: a prepreg, then a core
    /// (in a 4-layer foil build, prepreg · core · prepreg becomes
    /// prepreg · core · prepreg · core · prepreg).
    pub fn add_pair(&mut self, presets: &StackupPresets) -> Result<()> {
        if self.stackup.copper.len() + 2 > MAX_COPPER_LAYERS {
            return Err(Error::Invalid(format!(
                "a stackup has at most {MAX_COPPER_LAYERS} copper layers"
            )));
        }
        self.add_layer(presets, DielectricKind::Prepreg)?;
        self.add_layer(presets, DielectricKind::Core)
    }

    /// Remove inner foil `index` and the dielectric below it. Outer foils
    /// stay: a board always has its two sides.
    pub fn remove_layer(&mut self, index: usize) -> Result<()> {
        if index == 0 || index + 1 >= self.stackup.copper.len() {
            return Err(Error::Invalid(
                "only an inner copper layer can be removed".into(),
            ));
        }
        self.stackup.copper.remove(index);
        self.origin.remove(index);
        if index < self.stackup.dielectrics.len() {
            self.stackup.dielectrics.remove(index);
        }
        Ok(())
    }

    /// Swap row `row` with the row of its kind below it (`up`: above):
    /// two dielectrics trade places, or two inner foils, their copper going
    /// with them. Outer foils keep their place.
    pub fn move_row(&mut self, row: DraftRow, up: bool) -> Result<()> {
        let step = |i: usize| {
            if up {
                i.checked_sub(1)
            } else {
                i.checked_add(1)
            }
        };
        match row {
            DraftRow::Dielectric(i) => {
                let j = step(i)
                    .filter(|j| *j < self.stackup.dielectrics.len())
                    .ok_or_else(|| Error::Invalid("no dielectric to swap with".into()))?;
                self.stackup.dielectrics.swap(i, j);
            }
            DraftRow::Foil(i) => {
                let count = self.stackup.copper.len();
                let inner = |k: usize| k > 0 && k + 1 < count;
                let j = step(i)
                    .filter(|j| inner(i) && inner(*j))
                    .ok_or_else(|| Error::Invalid("only inner layers trade places".into()))?;
                self.stackup.copper.swap(i, j);
                self.origin.swap(i, j);
            }
        }
        Ok(())
    }

    /// The old layers this draft drops: no foil comes from them.
    pub fn removed(&self) -> Vec<CopperLayer> {
        self.old
            .layers()
            .into_iter()
            .filter(|l| !self.origin.contains(&Some(*l)))
            .collect()
    }

    /// Whether the draft differs from the stackup it started from.
    pub fn changed(&self) -> bool {
        self.stackup != self.old || !self.moves(&BTreeMap::new()).is_empty()
    }

    /// The moves the draft implies: each kept foil's copper follows it to
    /// its new name, and `dropped` sends a removed layer's copper to a
    /// layer of the new stackup.
    pub fn moves(&self, dropped: &BTreeMap<CopperLayer, CopperLayer>) -> Vec<LayerMove> {
        let layers = self.stackup.layers();
        let mut out: Vec<LayerMove> = self
            .origin
            .iter()
            .zip(&layers)
            .filter_map(|(from, to)| from.map(|from| LayerMove { from, to: *to }))
            .filter(|m| m.from != m.to)
            .collect();
        let removed = self.removed();
        out.extend(
            dropped
                .iter()
                .filter(|(from, to)| removed.contains(from) && layers.contains(to))
                .map(|(from, to)| LayerMove {
                    from: *from,
                    to: *to,
                }),
        );
        out
    }

    /// The edit that applies the draft.
    pub fn edit(&self, dropped: &BTreeMap<CopperLayer, CopperLayer>) -> StackupEdit {
        StackupEdit {
            stackup: self.stackup.clone(),
            moves: self.moves(dropped),
            removed: self.removed(),
        }
    }
}

#[cfg(test)]
#[path = "restack/tests.rs"]
mod tests;
