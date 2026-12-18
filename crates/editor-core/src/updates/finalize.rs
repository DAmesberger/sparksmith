//! The one finalization of an edited candidate, for every entry path: the
//! engine runs it after a direct operation, and an update's preview runs it
//! on the candidate the review shows and the apply commits. So a reviewed
//! edit and the same edit made directly end in the same design: the nets
//! are reconciled once, and the net changes of that one pass are what the
//! class assignments, pairs and length groups follow.
use crate::diagnostics::Result;
use crate::ids::Id;
use crate::layout::{self, outline::BoardShapeEvaluator};
use crate::model::Project;
use crate::{instances, interface, nets, rules, schematic};

/// How the operation that made the candidate finalizes.
pub(crate) struct Finalize<'a> {
    /// The copper graph of the base document, made only when parts move
    /// and carry their copper.
    pub graph: &'a layout::GraphSource<'a>,
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
    pub evaluator: Option<&'a dyn BoardShapeEvaluator>,
    /// Parts the operation moved by hand: their attached copper is carried.
    pub moved_parts: &'a [Id],
    /// They are a block's: those it takes over the board's edge are named.
    pub moved_block: bool,
    /// Selected loose copper a group drag slides with its parts.
    pub loose: Option<&'a layout::arrange::CopperMove>,
    /// A board edit that must keep every connection its parts carry.
    pub preserve_copper: bool,
    /// A reviewed update: routed nets may change membership, because the
    /// review listed the copper that goes.
    pub reviewed: bool,
    /// Only the assembly link's own commands move what the linked design
    /// drives.
    pub assembly_command: bool,
    /// A move on the sheet (a symbol, label, sheet symbol or wire segment
    /// dragged): it may connect a free pin where it lands, never join two
    /// nets that already connect pins ([`nets::refuse_moved_merges`]).
    pub sheet_move: bool,
    /// An explicit `layout.pin_swap` operation: unlocked copper on swapped nets
    /// was intentionally unrouted while locked copper was already refused.
    pub pin_swap: bool,
}

/// What a finalization changed besides the candidate itself.
pub(crate) struct Finalized {
    /// The copper re-routed to follow carried parts.
    pub rerouted: layout::router::reroute::Rerouted,
}

/// Finalize `project`, edited from `base`: the schematic's normal form and
/// nets, what follows the nets, the solved and carried parts, the board
/// fills, the routed-net guard, the interface's automatic datums and the
/// linked design's guards. A refusal leaves the caller's base untouched;
/// `project` is the caller's candidate.
pub(crate) fn finalize(
    base: &Project,
    project: &mut Project,
    f: &Finalize<'_>,
) -> Result<Finalized> {
    // A board edit leaves the schematic as it was: its normal form and nets
    // stand, so they are not derived again.
    let schematic_edited = !project.same_schematic(base);
    let changes = if schematic_edited {
        schematic::hierarchy::reconcile(base, project, f.reviewed, || {
            f.cancel
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        })?;
        schematic::tidy(project)?;
        // A removed part takes its variant overrides with it.
        instances::variants::follow_instances(project);
        // And it leaves its block.
        instances::blocks::follow_instances(project);
        let changes = nets::reconcile(project)?;
        if f.sheet_move && !f.reviewed {
            nets::refuse_moved_merges(base, project)?;
        }
        changes
    } else {
        nets::NetChanges::default()
    };
    // Clear any companion_of pointing to a removed instance so removing an
    // instance never leaves a dangling CompanionTarget.
    if project.instances.iter().any(|i| i.companion_of.is_some())
        || project
            .sheets
            .locals
            .iter()
            .any(|i| i.companion_of.is_some())
    {
        let live: std::collections::BTreeSet<Id> = project.instances.iter().map(|i| i.id).collect();
        for other in project.instances.iter_mut() {
            if other
                .companion_of
                .is_some_and(|target| !live.contains(&target.instance))
            {
                other.companion_of = None;
            }
        }
        for other in &mut project.sheets.locals {
            if other
                .companion_of
                .is_some_and(|target| !live.contains(&target.instance))
            {
                other.companion_of = None;
            }
        }
    }
    // Explicit net-class assignments follow their nets through merges and
    // splits; a net that no longer exists takes its assignment with it.
    // Pairs and length groups follow them too.
    let rules_ = &project.rules;
    if !rules_.assignments.is_empty()
        || !rules_.diff_pairs.is_empty()
        || !rules_.length_groups.is_empty()
    {
        let live: std::collections::BTreeSet<Id> = project.nets.iter().map(|n| n.id).collect();
        rules::netclass::follow_nets(
            &mut project.rules,
            &changes.merged,
            &changes.split,
            &changes.created,
            &live,
        );
        rules::signal::follow_nets(&mut project.rules, &changes.merged, &live);
    }
    // Dimensioned parts, fills and keepouts are solved after the board (and
    // a move that cannot land is refused); a solved part, like a part moved
    // by hand, carries the copper attached to its pads.
    let asked = (!project.part_dimensions.is_empty()).then(|| project.clone());
    let mut placed = layout::dimensions::follow(base, project, f.evaluator)?;
    let over_edge = match &asked {
        Some(asked) if !placed.is_empty() => {
            layout::dimensions::put_over_edge(base, asked, project, f.evaluator)
        }
        _ => Vec::new(),
    };
    for instance in f.moved_parts {
        if !placed.contains(instance) {
            placed.push(*instance);
        }
    }
    let mut rerouted = layout::router::reroute::Rerouted::default();
    if !placed.is_empty() {
        rerouted = layout::dimensions::carry(base, project, f.graph.get(), &placed, f.loose)?;
        if f.preserve_copper {
            layout::dimensions::protect_connections(base, project, &rerouted)?;
        }
    }
    // No edit leaves copper off the board. A resized board must hold its
    // tracks and vias where the carry left them: copper that followed its
    // parts onto a smaller board fits.
    layout::copper_stays(base, project)?;
    // Board-following fills take the (possibly changed) outline.
    layout::fill::follow_board(project)?;
    // Floorplan follows board outline edits, part placements and deleted objects.
    crate::plan::follow(base, project)?;
    if !f.reviewed && !f.pin_swap && schematic_edited {
        schematic::protect_routed_nets(base, project)?;
    }
    // The interface's automatic datums follow the board: a new hole takes a
    // new slot, a deleted one retires its slot.
    if let Some(table) = interface::auto::follow(base, project)? {
        project.interface = table.into();
    }
    // A board edit never moves what the linked design drives, and the loops
    // between the two files follow the edit (slice B5).
    if !f.assembly_command {
        interface::assembly_link::guard_driven(base, project, f.evaluator)?;
    }
    interface::assembly_link::follow_cycles(base, project, f.evaluator)?;
    rerouted.over_edge = over_edge;
    if f.moved_block {
        rerouted
            .over_edge
            .extend(layout::blocks::put_over_edge(base, project, f.moved_parts));
    }
    Ok(Finalized { rerouted })
}
