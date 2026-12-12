use super::*;

fn at(time: f64) -> Sample {
    Sample {
        time,
        command_only: true,
        ..Sample::default()
    }
}

/// ⌘ alone shows the badges once held for the delay, not before; a key
/// (a ⌘ chord), a click or a scroll while held hides them until ⌘ is let
/// go, and the next hold starts the timer again.
#[test]
fn the_hold_threshold_and_what_cancels_it() {
    let delay = f64::from(sparksmith_io::settings::HOLD_MS_DEFAULT) / 1000.0;
    let mut hold = Hold::default();
    assert!(!hold.update(at(10.0), delay));
    assert_eq!(hold.wake_in(10.0, delay), Some(delay));
    assert!(!hold.update(at(10.0 + delay - 0.01), delay));
    assert!(hold.update(at(10.0 + delay), delay), "shown at the delay");
    let chord = Sample {
        interrupted: true,
        ..at(10.6)
    };
    assert!(!hold.update(chord, delay), "⌘S hides it");
    assert!(!hold.update(at(12.0), delay), "still held: stays hidden");
    assert_eq!(hold.wake_in(12.0, delay), None);
    assert!(!hold.update(Sample::default(), delay), "let go");
    assert!(!hold.update(at(20.0), delay));
    // A ⌘-click before the delay never shows them.
    let click = Sample {
        interrupted: true,
        ..at(20.1)
    };
    assert!(!hold.update(click, delay));
    assert!(!hold.update(at(25.0), delay));
    // Another modifier with ⌘ is a chord in the making, not a hold.
    let mut hold = Hold::default();
    let shifted = Sample {
        command_only: false,
        ..at(30.0)
    };
    assert!(!hold.update(shifted, delay));
    assert!(!hold.update(shifted, delay));
}

/// ⌥ pressed and let go alone is a tap; ⌥ with a click, a key, a scroll or
/// another modifier (⌥-drag, Shift+⌥ navigation) is not.
#[test]
fn only_a_bare_alt_tap_counts() {
    let alt = |interrupted, alt_only| Sample {
        alt: true,
        alt_only,
        interrupted,
        ..Sample::default()
    };
    let up = Sample::default();
    let mut tap = AltTap::default();
    assert!(!tap.update(alt(false, true)));
    assert!(tap.update(up), "a tap");
    assert!(!tap.update(alt(false, true)));
    assert!(!tap.update(alt(true, true)), "⌥-click");
    assert!(!tap.update(up));
    assert!(!tap.update(alt(false, true)));
    assert!(!tap.update(alt(false, false)), "Shift joined");
    assert!(!tap.update(up));
    assert!(!tap.update(alt(false, true)));
    assert!(tap.update(up), "the next bare tap counts again");
}

/// The registry of control rects keeps its allocation: the same controls
/// drawn every frame never grow it.
#[test]
fn the_rect_registry_does_not_grow_per_frame() {
    let ctx = egui::Context::default();
    let mut copy = Vec::new();
    let mut capacities = Vec::new();
    for _ in 0..200 {
        crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            begin_frame(ui.ctx());
            for (i, id) in ["route", "via", "tune", "fill"].into_iter().enumerate() {
                let rect = Rect::from_min_size(pos2(i as f32 * 60.0, 0.0), vec2(56.0, 60.0));
                register(ui.ctx(), Target::Tool(id), rect);
            }
            register(ui.ctx(), Target::App(AppCommand::Save), Rect::ZERO);
            copy_targets(ui.ctx(), &mut copy);
            let capacity = ui
                .ctx()
                .data_mut(|d| d.get_temp_mut_or_default::<Targets>(slot()).capacity());
            capacities.push((capacity, copy.capacity()));
        });
        assert_eq!(copy.len(), 5);
    }
    assert!(
        capacities.windows(2).all(|w| w[0] == w[1]),
        "{capacities:?}"
    );
}

fn tips(entries: &[(&str, Option<char>)]) -> Vec<String> {
    let entries: Vec<TipEntry<'_>> = entries
        .iter()
        .map(|(title, key)| TipEntry {
            title,
            key: *key,
            late: false,
        })
        .collect();
    assign_tips(&entries)
}

/// A single-letter shortcut is the tip; otherwise the first letter while
/// free; otherwise two letters of the title, never starting with a
/// one-letter tip, never a digit.
#[test]
fn tips_follow_shortcuts_then_titles() {
    let got = tips(&[
        ("Layout", None),
        ("3D", None),
        ("Update PCB", None),
        ("Select", None),
        ("Route", Some('R')),
        ("Via", Some('V')),
        ("Tune", Some('T')),
        ("Shape", Some('B')),
        ("Fill", Some('P')),
        ("Refill", None),
        ("Production", None),
    ]);
    assert_eq!(
        got,
        ["L", "D", "U", "S", "R", "V", "T", "B", "P", "F", "C"]
            .map(str::to_owned)
            .to_vec()
    );
    // Same input, same tips.
    assert_eq!(
        got,
        tips(&[
            ("Layout", None),
            ("3D", None),
            ("Update PCB", None),
            ("Select", None),
            ("Route", Some('R')),
            ("Via", Some('V')),
            ("Tune", Some('T')),
            ("Shape", Some('B')),
            ("Fill", Some('P')),
            ("Refill", None),
            ("Production", None),
        ])
    );
    // A later word's initial before the first word's consonants.
    assert_eq!(
        tips(&[("Net label", None), ("New sheet", None)]),
        ["N", "S"].map(str::to_owned).to_vec()
    );
    // Two letters once every letter of the title is taken, never starting
    // with a one-letter tip.
    assert_eq!(
        tips(&[("Box", Some('B')), ("Bob", None)]),
        ["B", "OB"].map(str::to_owned).to_vec()
    );
}

#[test]
fn a_letter_key_is_a_tip_and_others_are_not() {
    use crate::commands::Chord;
    use egui::Key as K;
    assert_eq!(single_letter(Chord::key(K::R)), Some('R'));
    assert_eq!(single_letter(Chord::key(K::R).with_shift()), None);
    assert_eq!(single_letter(Chord::cmd(K::R)), None);
    assert_eq!(single_letter(Chord::key(K::Num1)), None);
    assert_eq!(single_letter(Chord::key(K::Slash)), None);
}

/// Beta.2 QA S1-08: a description that wraps grows its row, so no text of
/// the "Keys without a button" panel overlaps another.
#[test]
fn a_wrapped_panel_row_does_not_overlap_its_neighbours() {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let rows: Vec<(String, String)> = [
        ("Esc", "Cancel the tool or gesture, else deselect"),
        (
            "Delete",
            "Delete the selection's tracks, vias, fills and blocks, or a dimension",
        ),
        ("Ctrl+R", "Rotate the selected part or block 90°"),
        (
            "Shift+B",
            "Cycle block detail (by zoom, border, parts, pads and copper)",
        ),
        ("D", "Switch Layout and 3D"),
    ]
    .iter()
    .map(|(k, w)| ((*k).to_owned(), (*w).to_owned()))
    .collect();
    let mut texts: Vec<Rect> = Vec::new();
    for _ in 0..2 {
        let out = crate::test_frame::run(&ctx, Default::default(), |ui| {
            let painter = ui.painter().clone();
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1000.0));
            paint_panel(
                &painter,
                screen,
                egui::pos2(16.0, 600.0),
                "Keys without a button",
                &rows,
                Some("Middle-drag pans\nEvery key: Ctrl+/"),
            );
        });
        texts = out
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.visual_bounding_rect()),
                _ => None,
            })
            .collect();
    }
    assert!(texts.len() > rows.len(), "{texts:?}");
    for (i, a) in texts.iter().enumerate() {
        for b in texts.iter().skip(i + 1) {
            assert!(
                !a.shrink(0.5).intersects(b.shrink(0.5)),
                "texts overlap: {a:?} and {b:?}"
            );
        }
    }
}

/// Beta.2 QA S1-08: the app bar's caps ("Ctrl+S", "Ctrl+Z",
/// "Ctrl+Shift+Z", …) are wider than its buttons are apart; placed, no two
/// overlap, a free one keeps its place and a stepped one stays under its
/// button.
#[test]
fn caps_that_would_overlap_step_down() {
    let size = vec2(90.0, 18.0);
    let wanted: Vec<(egui::Pos2, egui::Vec2)> = (0..6)
        .map(|i| (egui::pos2(140.0 + 34.0 * i as f32, 40.0), size))
        .chain([(egui::pos2(900.0, 40.0), size)])
        .collect();
    let placed = place_caps(&wanted);
    assert_eq!(placed.len(), wanted.len());
    assert_eq!(placed[0], wanted[0].0, "the first keeps its place");
    assert_eq!(placed[6], wanted[6].0, "a cap with room keeps its place");
    for (i, a) in placed.iter().enumerate() {
        assert_eq!(a.x, wanted[i].0.x, "a cap stays under its button");
        for b in placed.iter().skip(i + 1) {
            let (ra, rb) = (
                Rect::from_center_size(*a, size),
                Rect::from_center_size(*b, size),
            );
            assert!(!ra.intersects(rb), "caps overlap: {ra:?} and {rb:?}");
        }
    }
}
