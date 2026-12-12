//! A part's row in the Browser, clicked while PCB is shown, selects the
//! part there (run 3, A11): the workspace stays and the Placement card is
//! the part's.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::accesskit::Role;

#[test]
fn a_part_row_in_pcb_selects_the_placement_there() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.pcb.set_3d(false);
    ax.settle();
    let r1 = ax
        .app
        .engine
        .project()
        .instance_by_designator("R1")
        .ok_or("no R1")?
        .id;
    ax.app.pick(browser::Pick::Instance(r1));
    ax.settle();
    assert_eq!(ax.app.workspace, Workspace::Pcb, "stays in PCB");
    assert_eq!(ax.app.pcb.selected_instance(), Some(r1));
    assert!(ax.has(Role::Label, "Placement") || ax.texts.iter().any(|t| t.starts_with("R1")));
    // In the schematic the same row still shows the symbol.
    ax.app.workspace = Workspace::Schematic;
    ax.app.pick(browser::Pick::Instance(r1));
    ax.settle();
    assert_eq!(ax.app.workspace, Workspace::Schematic);
    assert_eq!(ax.app.schematic.selected_instance(), Some(r1));
    Ok(())
}

/// Beta.2 QA (shard 4, low): the Browser listed the board, placements and
/// tracks but no fills. Its PCB branch has a Fills folder, each fill by
/// name with its net and layer; a fill's row selects it in PCB.
#[test]
fn the_browser_lists_the_fills_and_a_row_selects_one() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::with_engine(Engine::showcase()?, Workspace::Pcb)?;
    // Tall enough for the fill rows under the folder.
    ax.window = egui::vec2(1380.0, 1400.0);
    ax.app.pcb.set_3d(false);
    ax.settle();
    let fill = ax
        .app
        .engine
        .project()
        .fills
        .first()
        .cloned()
        .ok_or("the showcase has no fill")?;
    let count = ax.app.engine.project().fills.len().to_string();
    let folder = ax.find(Role::Button, "Fills")?;
    assert!(
        ax.texts.iter().any(|t| *t == count),
        "the folder counts the fills: {count}"
    );
    ax.click_at(folder.center());
    ax.settle();
    let label = if fill.name.trim().is_empty() {
        format!("Fill {}", fill.id)
    } else {
        fill.name.clone()
    };
    ax.click(Role::Button, &label)?;
    ax.settle();
    assert_eq!(ax.app.workspace, Workspace::Pcb);
    assert_eq!(ax.app.pcb.selected_fill(), Some(fill.id));
    Ok(())
}
