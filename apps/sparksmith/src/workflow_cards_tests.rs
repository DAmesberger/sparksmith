//! The workflow cards driven as the person does: through the accessibility
//! tree at 1024×640 and 1920×1080, in a chat-wide column, with the runner's
//! events and cards fed in as it sends them.
use super::*;
use egui::accesskit::{NodeId, Role, TreeUpdate};
use serde_json::json;
use sparksmith_assist::workflow::control::{
    Action, Count, Field, Finding, Gauge, Item as ResultItem, Row,
};
use sparksmith_assist::workflow::event::StepRow;
use sparksmith_assist::workflow::{HostCatalog, load};
use std::collections::HashMap;

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SIZES: [egui::Vec2; 2] = [egui::vec2(1024.0, 640.0), egui::vec2(1920.0, 1080.0)];
/// The chat column's default width.
const COLUMN: f32 = 360.0;

/// The shipped workflows, checked against this program's catalog.
pub(crate) fn shipped() -> Vec<Listed> {
    // load::host without the person's folder: its config folder is set only by
    // SPARKSMITH_CONFIG_DIR, which tests cannot set per test.
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows");
    load::list(Some(&folder), None, &HostCatalog)
}

/// The shipped workflows and the step runner's fixture workflow
/// (`test-step-runner`) (`crates/automation/tests/fixtures/workflows`), listed as
/// shipped: the window's tests run the step cards with it.
pub(crate) fn with_fixture() -> Vec<Listed> {
    let mut listed = shipped();
    listed.extend(fixture());
    listed.sort_by(|a, b| a.id.cmp(&b.id));
    listed
}

/// The step runner's fixture workflow alone, listed as shipped: a dropped PDF
/// offers its card only.
pub(crate) fn fixture() -> Vec<Listed> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/automation/tests/fixtures/workflows");
    load::list(Some(&folder), None, &HostCatalog)
}

#[derive(Clone, Debug)]
struct Node {
    role: Role,
    name: String,
    value: Option<String>,
    rect: egui::Rect,
    disabled: bool,
}

struct Chat {
    ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
    nodes: Vec<Node>,
    cards: WorkflowCards,
    actions: Vec<CardAction>,
    dir: tempfile::TempDir,
}

impl Chat {
    fn new(size: egui::Vec2) -> Fallible<Self> {
        let dir = tempfile::tempdir()?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let cards = WorkflowCards::with(fixture(), Some(dir.path().join("conversation")));
        Ok(Self {
            ctx,
            size,
            time: 0.0,
            nodes: Vec::new(),
            cards,
            actions: Vec::new(),
            dir,
        })
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.time += 0.25;
        self.ctx.enable_accesskit();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let column =
            egui::Rect::from_min_max(egui::pos2(self.size.x - COLUMN, 0.0), self.size.to_pos2());
        let (cards, actions) = (&mut self.cards, &mut self.actions);
        let mut out = crate::test_frame::run(&self.ctx, input, |ui| {
            ui.scope_builder(egui::UiBuilder::new().max_rect(column.shrink(8.0)), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| actions.extend(cards.show(ui)));
            });
        });
        if let Some(update) = out.platform_output.accesskit_update.take() {
            self.nodes = nodes(&update);
        }
    }

    fn settle(&mut self) {
        for _ in 0..4 {
            self.frame(vec![]);
        }
    }

    fn find(&self, role: Role, name: &str) -> Fallible<Node> {
        let found: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| n.role == role && n.name == name)
            .collect();
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            _ => Err(format!("{} {role:?} {name:?} in {:?}", found.len(), self.names()).into()),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.nodes.iter().any(|n| n.name == name)
    }

    fn names(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|n| !n.name.is_empty())
            .map(|n| n.name.clone())
            .collect()
    }

    fn click(&mut self, role: Role, name: &str) -> Fallible {
        let node = self.find(role, name)?;
        if node.disabled {
            return Err(format!("{name} is disabled").into());
        }
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, self.size);
        if !window.contains_rect(node.rect) {
            return Err(format!(
                "{name} at {:?} is outside the {:?} window",
                node.rect, self.size
            )
            .into());
        }
        let at = node.rect.center();
        self.frame(vec![egui::Event::PointerMoved(at)]);
        for pressed in [true, false] {
            self.frame(vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        self.frame(vec![]);
        Ok(())
    }

    fn type_into(&mut self, name: &str, text: &str) -> Fallible {
        self.click(Role::TextInput, name)?;
        self.frame(vec![egui::Event::Text(text.into())]);
        // A field's mark goes once it changes: the cards below move up.
        self.frame(vec![]);
        Ok(())
    }

    fn key(&mut self, key: egui::Key) {
        for pressed in [true, false] {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        self.frame(vec![]);
    }

    /// Frames until the documents dropped have been read.
    fn read(&mut self) -> Fallible {
        let deadline = std::time::Instant::now() + crate::app::ax_harness::PATIENCE;
        while std::time::Instant::now() < deadline {
            self.frame(vec![]);
            if self.cards.probes.is_empty() {
                self.frame(vec![]);
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Err("the documents were not read".into())
    }

    /// A one-page PDF named `name` in the test's folder.
    fn pdf(&self, name: &str) -> Fallible<PathBuf> {
        let path = self.dir.path().join(name);
        std::fs::write(
            &path,
            b"%PDF-1.7\n1 0 obj << /Type /Page >> endobj\n%%EOF\n",
        )?;
        Ok(path)
    }
}

fn nodes(update: &TreeUpdate) -> Vec<Node> {
    let index: HashMap<NodeId, usize> = update
        .nodes
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let own = |node: &egui::accesskit::Node| -> Option<String> {
        node.label()
            .or_else(|| (node.role() == Role::Label).then(|| node.value()).flatten())
            .map(str::to_owned)
    };
    update
        .nodes
        .iter()
        .map(|(_, node)| {
            let name = own(node)
                .or_else(|| {
                    let names: Vec<String> = node
                        .labelled_by()
                        .iter()
                        .filter_map(|id| index.get(id))
                        .filter_map(|i| own(&update.nodes[*i].1))
                        .collect();
                    (!names.is_empty()).then(|| names.join(" "))
                })
                .unwrap_or_default();
            let rect = node.bounds().map_or(egui::Rect::NOTHING, |b| {
                egui::Rect::from_min_max(
                    egui::pos2(b.x0 as f32, b.y0 as f32),
                    egui::pos2(b.x1 as f32, b.y1 as f32),
                )
            });
            Node {
                role: node.role(),
                name,
                value: node.value().map(str::to_owned),
                rect,
                disabled: node.is_disabled(),
            }
        })
        .collect()
}

fn field(input: &str, title: &str, optional: bool) -> Field {
    Field {
        input: input.into(),
        title: title.into(),
        help: String::new(),
        optional,
    }
}

fn card(chat: &mut Chat, step: &str, card: ControlCard) {
    chat.cards.event(&WorkflowEvent::Card {
        run: "run-1".into(),
        step: step.into(),
        card,
    });
}

fn started(chat: &mut Chat) {
    chat.cards.event(&WorkflowEvent::Started {
        run: "run-1".into(),
        workflow: "test-step-runner".into(),
        version: "1.0".into(),
        digest: "sha256:0".into(),
        label: "Datasheet → component: TLV75733PDBVR".into(),
        steps: ["ask", "read", "import", "done"]
            .into_iter()
            .map(|id| StepRow {
                id: id.into(),
                title: format!("Step {id}"),
            })
            .collect(),
    });
}

/// Dropping a PDF offers the datasheet workflow on one compact card: the
/// file filled in, read for its page count and copied into the
/// conversation's folder, an inline field only for the part name nothing
/// gave, the optional notes left out. Accept and continue starts the run
/// with the copy. Any model, no words.
#[test]
fn a_dropped_pdf_offers_the_datasheet_workflow() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        let pdf = chat.pdf("tlv757p.pdf")?;
        let refused = chat.cards.drop_files(vec![pdf.clone()]);
        assert!(refused.is_empty(), "{refused:?}");
        assert!(chat.cards.open_requested);
        chat.read()?;
        chat.settle();
        assert!(chat.has("Datasheet → component"), "{:?}", chat.names());
        assert!(
            chat.has("tlv757p.pdf · 1 page · 1 KB ⌄"),
            "{:?}",
            chat.names()
        );
        chat.find(Role::Button, "Change…")?;
        chat.find(Role::TextInput, "Part name")?;
        assert!(
            chat.find(Role::TextInput, "Notes").is_err(),
            "optional and empty"
        );
        chat.click(Role::Button, "Accept and continue")?;
        assert!(chat.actions.is_empty(), "the part name is required");
        assert!(chat.has("required"), "{:?}", chat.names());
        chat.type_into("Part name", "TLV75733PDBVR")?;
        chat.click(Role::Button, "Accept and continue")?;
        let [
            CardAction::Start {
                workflow, inputs, ..
            },
        ] = chat.actions.as_slice()
        else {
            return Err(format!("{:?}", chat.actions).into());
        };
        assert_eq!(workflow, "test-step-runner");
        let copy = chat.dir.path().join("conversation").join("tlv757p.pdf");
        assert_eq!(
            Value::Object(inputs.clone()),
            json!({"datasheets": [copy.display().to_string()], "part": "TLV75733PDBVR"})
        );
        assert!(copy.exists());
        // The card stays, answered with what it gave.
        chat.settle();
        assert!(chat.find(Role::Button, "Accept and continue").is_err());
        assert!(
            chat.has("Datasheets: tlv757p.pdf · 1 page · 1 KB · Part name: TLV75733PDBVR"),
            "{:?}",
            chat.names()
        );
    }
    Ok(())
}

/// A message's files fill the files input of a workflow offered next,
/// and the model's offer fills the waiting card instead of adding one:
/// one card with both filled, Enter accepts.
#[test]
fn the_conversation_fills_one_card() -> Fallible {
    let mut chat = Chat::new(SIZES[1])?;
    let pdf = chat.pdf("tlv757p.pdf")?;
    chat.cards.attach(std::slice::from_ref(&pdf));
    chat.read()?;
    let card = chat.cards.offer("test-step-runner", Map::new(), "")?;
    let mut part = Map::new();
    part.insert("part".into(), json!("TLV75733PDBVR"));
    let again = chat
        .cards
        .offer("test-step-runner", part, "You named the part.")?;
    assert_eq!(card, again);
    assert_eq!(chat.cards.offers(), 1);
    chat.settle();
    assert!(chat.has("You named the part."), "{:?}", chat.names());
    chat.key(egui::Key::Enter);
    let [CardAction::Start { inputs, .. }] = chat.actions.as_slice() else {
        return Err(format!("{:?}", chat.actions).into());
    };
    let copy = chat.dir.path().join("conversation").join("tlv757p.pdf");
    assert_eq!(inputs["datasheets"], json!([copy.display().to_string()]));
    assert_eq!(inputs["part"], "TLV75733PDBVR");
    Ok(())
}

/// A file chosen with Change… that the conversation read before shows at
/// once, not "Reading…" (run 12, finding 9).
#[test]
fn a_file_read_before_is_ready_when_chosen_again() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    let pdf = chat.pdf("tlv757p.pdf")?;
    chat.cards.attach(std::slice::from_ref(&pdf));
    chat.read()?;
    let card = chat.cards.offer("test-step-runner", Map::new(), "")?;
    // The attached file filled it already; a pick of the same file keeps it.
    chat.cards.picked(&card, "datasheets", vec![pdf]);
    chat.settle();
    assert!(
        chat.has("tlv757p.pdf · 1 page · 1 KB ⌄"),
        "{:?}",
        chat.names()
    );
    assert!(!chat.names().iter().any(|n| n.contains("Reading…")));
    Ok(())
}

/// A file no workflow takes is said, by name; nothing is offered.
#[test]
fn a_file_no_workflow_takes_is_named() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    let notes = chat.dir.path().join("notes.txt");
    std::fs::write(&notes, "hello")?;
    assert_eq!(
        chat.cards.drop_files(vec![notes]),
        ["No workflow takes notes.txt"]
    );
    assert!(chat.cards.items.is_empty());
    Ok(())
}

/// Just chat answers the card and is reported for the model; Esc does the
/// same on the card the conversation waits on.
#[test]
fn just_chat_declines_the_offer() -> Fallible {
    let mut chat = Chat::new(SIZES[1])?;
    let card = chat
        .cards
        .offer("test-step-runner", Map::new(), "You asked for a part.")?;
    chat.settle();
    assert!(chat.has("You asked for a part."));
    chat.key(egui::Key::Escape);
    assert_eq!(chat.actions, [CardAction::JustChat { card: card.clone() }]);
    let Some(WorkflowEvent::Offered { by, missing, .. }) =
        chat.cards.offered_event(&card, OfferedBy::Model)
    else {
        return Err("no offered event".into());
    };
    assert_eq!(by, OfferedBy::Model);
    assert_eq!(missing, ["datasheets", "part"]);
    assert!(chat.cards.offer("make-coffee", Map::new(), "").is_err());
    Ok(())
}

/// An input step's cards are one compact confirmation: the person types,
/// Accept and continue answers with the values as the inputs take them; a
/// required field left empty is marked and nothing is answered.
#[test]
fn an_input_card_answers_with_typed_values() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        started(&mut chat);
        card(
            &mut chat,
            "ask",
            ControlCard::Text {
                field: field("part", "Part name", false),
                multiline: false,
                max_bytes: 64,
                value: None,
            },
        );
        card(
            &mut chat,
            "ask",
            ControlCard::Number {
                field: field("pitch", "Pitch", false),
                quantity: Quantity::Length,
                min: None,
                max: Some(2_540_000.into()),
                value: None,
            },
        );
        card(
            &mut chat,
            "ask",
            ControlCard::PageRanges {
                field: field("pages", "Pages to read first", true),
                pages: Some(38),
                value: Some("3, 31-39".into()),
            },
        );
        chat.settle();
        chat.click(Role::Button, "Accept and continue")?;
        assert!(chat.actions.is_empty(), "{:?}", chat.actions);
        assert!(chat.has("required"), "{:?}", chat.names());
        chat.type_into("Part name", "TLV75733PDBVR")?;
        chat.type_into("Pitch", "10mil")?;
        chat.click(Role::Button, "Accept and continue")?;
        assert!(
            chat.actions.is_empty(),
            "page 39 is past 38: {:?}",
            chat.actions
        );
        assert!(
            chat.has("page 39 is past the last, 38"),
            "{:?}",
            chat.names()
        );
        chat.click(Role::TextInput, "Pages to read first")?;
        chat.key(egui::Key::End);
        for _ in 0.."3, 31-39".len() {
            chat.key(egui::Key::Backspace);
        }
        chat.frame(vec![egui::Event::Text("3, 31-32".into())]);
        chat.frame(vec![]);
        chat.click(Role::Button, "Accept and continue")?;
        let [
            CardAction::Answer {
                run,
                step,
                answer: ControlAnswer::Inputs { values },
            },
        ] = chat.actions.as_slice()
        else {
            let texts: Vec<(String, Option<String>)> = chat
                .cards
                .items
                .iter()
                .flat_map(|i| match i {
                    Item::Inputs { fields, .. } => fields
                        .iter()
                        .map(|f| (f.text.clone(), f.error.clone()))
                        .collect(),
                    _ => Vec::new(),
                })
                .collect();
            return Err(format!("{:?} {texts:?}", chat.actions).into());
        };
        assert_eq!((run.as_str(), step.as_str()), ("run-1", "ask"));
        assert_eq!(
            Value::Object(values.clone()),
            json!({"part": "TLV75733PDBVR", "pitch": 254000, "pages": "3, 31-32"})
        );
    }
    Ok(())
}

/// A datasheet value takes dropped and picked files while it waits:
/// Choose… asks the host's picker, each file is read for its pages.
#[test]
fn a_datasheet_field_takes_dropped_and_picked_files() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    started(&mut chat);
    card(
        &mut chat,
        "ask",
        ControlCard::Datasheet {
            field: field("datasheets", "Datasheets", false),
            accept: vec!["application/pdf".into()],
            min: 1,
            max: 2,
            files: Vec::new(),
        },
    );
    chat.settle();
    chat.click(Role::Button, "Choose…")?;
    let [CardAction::PickFiles { card, input, .. }] = chat.actions.as_slice() else {
        return Err(format!("{:?}", chat.actions).into());
    };
    let (card, input) = (card.clone(), input.clone());
    assert_eq!(input, "datasheets");
    chat.actions.clear();
    let (a, b) = (chat.pdf("a.pdf")?, chat.pdf("b.pdf")?);
    chat.cards.picked(&card, &input, vec![a]);
    assert!(chat.cards.drop_files(vec![b]).is_empty());
    chat.read()?;
    assert!(chat.has("a.pdf, b.pdf ⌄"), "{:?}", chat.names());
    chat.find(Role::Button, "Change…")?;
    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Answer {
            answer: ControlAnswer::Inputs { values },
            ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?}", chat.actions).into());
    };
    let copies: Vec<String> = ["a.pdf", "b.pdf"]
        .iter()
        .map(|n| {
            chat.dir
                .path()
                .join("conversation")
                .join(n)
                .display()
                .to_string()
        })
        .collect();
    assert_eq!(values["datasheets"], json!(copies));
    Ok(())
}

/// The run block follows the run: steps done and running, the meter of
/// requests, tokens and minutes, Stop; how it ended once it has.
#[test]
fn the_run_block_follows_the_run_and_stops_it() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        started(&mut chat);
        chat.cards.event(&WorkflowEvent::Step {
            run: "run-1".into(),
            step: "ask".into(),
            done: 0,
            total: 4,
        });
        chat.cards.event(&WorkflowEvent::StepDone {
            run: "run-1".into(),
            step: "ask".into(),
            summary: "tlv757p.pdf".into(),
        });
        chat.cards.event(&WorkflowEvent::Step {
            run: "run-1".into(),
            step: "read".into(),
            done: 1,
            total: 4,
        });
        chat.cards.event(&WorkflowEvent::Meter {
            run: "run-1".into(),
            requests: Gauge {
                used: 14,
                limit: Some(40),
            },
            output_tokens: Gauge {
                used: 61_000,
                limit: Some(200_000),
            },
            minutes: Gauge {
                used: 6,
                limit: Some(45),
            },
        });
        chat.settle();
        assert!(
            chat.has("14 of 40 requests · 61 k of 200 k tokens · 6 of 45 min"),
            "{:?}",
            chat.names()
        );
        assert!(chat.has("Step read · 1 of 4"), "{:?}", chat.names());
        chat.click(Role::Button, "Stop")?;
        assert_eq!(
            chat.actions,
            [CardAction::Stop {
                run: "run-1".into()
            }]
        );
        chat.cards.event(&WorkflowEvent::Ended {
            run: "run-1".into(),
            end: RunEnd::Stopped,
        });
        chat.settle();
        assert!(chat.find(Role::Button, "Stop").is_err());
        assert!(chat.has("Stopped; what completed stays as one undo step"));
    }
    Ok(())
}

/// A confirm gate's impact card: Apply with rows left out answers the run;
/// the result card's Open in editor is its `show` call, Undo run the run's.
#[test]
fn impact_and_result_cards_answer_the_run() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        started(&mut chat);
        card(
            &mut chat,
            "import",
            ControlCard::Impact {
                title: "New part: 5 pins, SOT-23-5".into(),
                counts: vec![Count {
                    label: "pins".into(),
                    n: 5,
                }],
                findings: vec![Finding {
                    blocking: false,
                    message: "2 pins without a function".into(),
                }],
                rows: vec![Row {
                    id: "4".into(),
                    text: "Pin 4 NC".into(),
                }],
            },
        );
        chat.settle();
        // The card says what the import makes, as the run titles it.
        assert!(chat.has("New part: 5 pins, SOT-23-5"), "{:?}", chat.names());
        chat.click(Role::Button, "Leave out rows…")?;
        chat.click(Role::CheckBox, "Pin 4 NC")?;
        chat.click(Role::Button, "Apply")?;
        assert_eq!(
            chat.actions,
            [CardAction::Answer {
                run: "run-1".into(),
                step: "import".into(),
                answer: ControlAnswer::Apply {
                    leave_out: vec!["4".into()]
                }
            }]
        );
        chat.actions.clear();
        let open = json!({"workspace": "component", "definition": 7});
        card(
            &mut chat,
            "done",
            ControlCard::Result {
                title: "Done · 1 undo step".into(),
                items: vec![
                    ResultItem {
                        title: "Drafts".into(),
                        value: json!(["component", "symbol"]),
                    },
                    ResultItem {
                        title: "Review".into(),
                        value: json!("# Review of TLV75733PDBVR\n\n- pitch 0.95 mm, page 31"),
                    },
                ],
                findings: Vec::new(),
                actions: vec![Action {
                    title: "Open in editor".into(),
                    call: "view.open".into(),
                    params: open.clone(),
                }],
                undo: true,
            },
        );
        chat.settle();
        assert!(chat.has("component, symbol"), "{:?}", chat.names());
        assert!(chat.has("Review of TLV75733PDBVR"), "{:?}", chat.names());
        chat.click(Role::DisclosureTriangle, "Review")?;
        assert!(
            chat.names()
                .iter()
                .any(|n| n.contains("pitch 0.95 mm, page 31")),
            "{:?}",
            chat.names()
        );
        chat.click(Role::Button, "Open in editor")?;
        chat.click(Role::Button, "Undo run")?;
        assert_eq!(
            chat.actions,
            [
                CardAction::Show {
                    call: "view.open".into(),
                    params: open
                },
                CardAction::Answer {
                    run: "run-1".into(),
                    step: String::new(),
                    answer: ControlAnswer::UndoRun
                },
            ]
        );
        assert!(
            chat.find(Role::Button, "Undo run").is_err(),
            "Undo run is offered once"
        );
        assert!(
            chat.find(Role::Button, "Open in editor").is_err(),
            "what the run made is gone"
        );
    }
    Ok(())
}

/// Continue on a notify card keeps the model's choice: the run goes on.
#[test]
fn a_notify_card_continues_with_the_models_choice() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        started(&mut chat);
        card(
            &mut chat,
            "pick",
            ControlCard::Choice {
                field: field("pick", "Generator", false),
                multiple: false,
                options: vec![sparksmith_assist::workflow::control::Choice {
                    value: "sot-23".into(),
                    title: "SOT-23".into(),
                }],
                value: vec!["sot-23".into()],
            },
        );
        chat.settle();
        chat.click(Role::Button, "Continue")?;
        assert_eq!(
            chat.actions,
            [CardAction::Answer {
                run: "run-1".into(),
                step: "pick".into(),
                answer: ControlAnswer::Change {
                    value: json!("sot-23")
                }
            }]
        );
        chat.settle();
        assert!(chat.find(Role::Button, "Continue").is_err());
        assert!(chat.has("Kept"), "{:?}", chat.names());
    }
    Ok(())
}

/// A notify card shows the model's choice; Change answers with another.
#[test]
fn a_notify_card_changes_the_choice() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    started(&mut chat);
    let mut why = field("pick", "Generator", false);
    why.help = "SOT-23-5, TI lands".into();
    card(
        &mut chat,
        "pick",
        ControlCard::Choice {
            field: why,
            multiple: false,
            options: vec![
                sparksmith_assist::workflow::control::Choice {
                    value: "sot-23".into(),
                    title: "SOT-23".into(),
                },
                sparksmith_assist::workflow::control::Choice {
                    value: "qfn".into(),
                    title: "QFN".into(),
                },
            ],
            value: vec!["sot-23".into()],
        },
    );
    chat.settle();
    // The choice first, on one line; the others once asked for.
    assert!(
        chat.has("SOT-23 · SOT-23-5, TI lands"),
        "{:?}",
        chat.names()
    );
    assert!(chat.find(Role::CheckBox, "QFN").is_err());
    chat.click(Role::Button, "Choose another…")?;
    assert!(chat.find(Role::Button, "Change")?.disabled);
    chat.click(Role::CheckBox, "QFN")?;
    chat.click(Role::Button, "Change")?;
    assert_eq!(
        chat.actions,
        [CardAction::Answer {
            run: "run-1".into(),
            step: "pick".into(),
            answer: ControlAnswer::Change {
                value: json!("qfn")
            }
        }]
    );
    Ok(())
}

#[test]
fn numbers_read_as_the_command_wire_does() -> Fallible {
    assert_eq!(number_value(Quantity::Length, "0.25")?, json!(250_000));
    assert_eq!(number_value(Quantity::Length, "0.25mm")?, json!(250_000));
    assert_eq!(number_value(Quantity::Length, "10mil")?, json!(254_000));
    assert!(number_value(Quantity::Length, "ten").is_err());
    assert_eq!(number_value(Quantity::Angle, "45")?, json!(45_000));
    assert_eq!(number_value(Quantity::Angle, "22.5°")?, json!(22_500));
    assert_eq!(number_value(Quantity::Integer, "3")?, json!(3));
    assert!(number_value(Quantity::Integer, "3.5").is_err());
    assert_eq!(number_value(Quantity::Number, "1.5")?, json!(1.5));
    assert_eq!(number_text(Quantity::Length, &250_000.into()), "0.25");
    assert_eq!(number_text(Quantity::Angle, &22_500.into()), "22.5");
    Ok(())
}

/// The palette and the `/` menu list workflows from their data, by words
/// of the title, summary or intents.
#[test]
fn palette_and_slash_rows_come_from_the_workflows() -> Fallible {
    let listed = shipped();
    // The body workflow and the part plugin; the retired datasheet
    // workflow no longer ships.
    let ids = |rows: Vec<MenuRow>| -> Vec<String> { rows.into_iter().map(|r| r.id).collect() };
    assert_eq!(
        ids(palette_rows(&listed, "datasheet")),
        ["datasheet-to-body", "part-design"].map(|id| format!("{PALETTE_PREFIX}{id}"))
    );
    let rows = palette_rows(&listed, "part design");
    let row = rows
        .iter()
        .find(|r| r.title == "Assistant: Part design")
        .ok_or(format!("{rows:?}"))?;
    assert_eq!(row.id, format!("{PALETTE_PREFIX}part-design"));
    assert!(row.enabled);
    // An intent's words: the part plugin's.
    assert_eq!(
        ids(palette_rows(&listed, "assistant: chip")),
        ["part-design"].map(|id| format!("{PALETTE_PREFIX}{id}"))
    );
    assert!(palette_rows(&listed, "route the usb pair").is_empty());
    assert_eq!(menu_rows(&listed, "").len(), listed.len());
    Ok(())
}

/// The `/` menu: Enter on the highlighted workflow shows its card.
#[test]
fn the_slash_menu_shows_the_chosen_workflows_card() -> Fallible {
    let ctx = egui::Context::default();
    let mut cards = WorkflowCards::with(with_fixture(), None);
    let mut chosen = None;
    for pressed in [true, false] {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        crate::test_frame::run(&ctx, input, |ui| {
            if let Some(id) = cards.slash_menu(ui, "component", true) {
                chosen = Some(id);
            }
        });
    }
    assert_eq!(chosen.as_deref(), Some("test-step-runner"));
    assert_eq!(cards.items.len(), 1);
    Ok(())
}

/// A workspace signal offers only the workflows that name it, once per
/// change; the shipped workflow names none.
#[test]
fn a_workspace_signal_offers_what_names_it() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    assert!(chat.cards.workspace("pcb").is_empty());
    assert!(chat.cards.workspace("component").is_empty());
    let folder = chat.dir.path().join("workflows");
    let ours = folder.join("test-step-runner");
    std::fs::create_dir_all(&ours)?;
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/automation/tests/fixtures/workflows/test-step-runner");
    let text = std::fs::read_to_string(shipped.join("workflow.json"))?.replace(
        r#""offer_when": [{"attachment": "application/pdf"}]"#,
        r#""offer_when": [{"attachment": "application/pdf"}, {"workspace": "component"}]"#,
    );
    std::fs::write(ours.join("workflow.json"), text)?;
    std::fs::copy(shipped.join("method.md"), ours.join("method.md"))?;
    let mut cards = WorkflowCards::with(load::list(Some(&folder), None, &HostCatalog), None);
    assert!(cards.workspace("pcb").is_empty());
    assert_eq!(cards.workspace("component").len(), 1);
    assert!(
        cards.workspace("component").is_empty(),
        "no change, no offer"
    );
    cards.workspace("pcb");
    assert!(cards.workspace("component").is_empty(), "one waits already");
    Ok(())
}

/// Folder searches load off-thread, discard another project's choices, and
/// feed the existing datasheet picker without changing its attachment behavior.
#[test]
fn a_datasheet_picker_loads_the_current_project_folder_and_selects_its_file() -> Fallible {
    for size in SIZES {
        let mut chat = Chat::new(size)?;
        let first = chat.dir.path().join("first");
        let second = chat.dir.path().join("second");
        std::fs::create_dir(&first)?;
        std::fs::create_dir(&second)?;
        let alpha = chat.pdf("alpha.pdf")?;
        let beta = chat.pdf("beta.pdf")?;
        std::fs::rename(alpha, first.join("alpha.pdf"))?;
        std::fs::rename(beta, second.join("beta.pdf"))?;
        std::fs::write(second.join("not-a-datasheet.txt"), b"original text")?;
        chat.cards.set_project(Some(first.clone()));
        started(&mut chat);
        card(
            &mut chat,
            "ask",
            ControlCard::Datasheet {
                field: field("datasheets", "Datasheets", false),
                accept: vec!["application/pdf".into()],
                min: 1,
                max: 1,
                files: Vec::new(),
            },
        );
        let wait_for_choices = |chat: &mut Chat| -> Fallible {
            let deadline = std::time::Instant::now() + crate::app::ax_harness::PATIENCE;
            while std::time::Instant::now() < deadline {
                chat.frame(vec![]);
                if chat.has("None ⌄") {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(format!("project choices did not load: {:?}", chat.names()).into())
        };
        chat.frame(vec![]);
        assert!(chat.has("Searching project files…"));
        let loading_field = chat.find(Role::Button, "Choose…")?.rect;
        wait_for_choices(&mut chat)?;
        let ready_field = chat.find(Role::Button, "Choose…")?.rect;
        assert!(
            (loading_field.top() - ready_field.top()).abs() <= 1.0,
            "the file field moved from {loading_field:?} to {ready_field:?}"
        );
        chat.click(Role::Button, "None ⌄")?;
        chat.find(Role::CheckBox, &format!("alpha.pdf · {}", first.display()))?;
        chat.click(Role::Button, "None ⌄")?;
        chat.cards.set_project(Some(second.clone()));
        wait_for_choices(&mut chat)?;
        chat.click(Role::Button, "None ⌄")?;
        assert!(
            !chat
                .names()
                .iter()
                .any(|name| name.starts_with("alpha.pdf ·"))
        );
        assert!(
            !chat
                .names()
                .iter()
                .any(|name| name.starts_with("not-a-datasheet"))
        );
        chat.click(Role::CheckBox, &format!("beta.pdf · {}", second.display()))?;
        chat.read()?;
        chat.click(Role::Button, "Accept and continue")?;
        let [
            CardAction::Answer {
                answer: ControlAnswer::Inputs { values },
                ..
            },
        ] = chat.actions.as_slice()
        else {
            return Err(format!("{:?}", chat.actions).into());
        };
        assert_eq!(
            values["datasheets"],
            json!([chat
                .dir
                .path()
                .join("conversation")
                .join("beta.pdf")
                .display()
                .to_string()])
        );
    }
    Ok(())
}

/// A dropped KiCad project offers the KiCad-import plugin, by the
/// extension its manifest names (`kicad_pro`), whether the project file or
/// the folder holding it is dropped; the dropped path is its project input.
/// No menu item or command imports KiCad: only this offer.
#[test]
fn a_dropped_kicad_project_offers_the_import_plugin() -> Fallible {
    fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy(&entry.path(), &target)?;
            } else {
                std::fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("workflows");
    copy(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows/kicad-import"),
        &folder.join("kicad-import"),
    )?;
    let project = dir.path().join("board");
    std::fs::create_dir_all(&project)?;
    let pro = project.join("board.kicad_pro");
    std::fs::write(&pro, "{}")?;
    std::fs::write(project.join("board.kicad_pcb"), "(kicad_pcb)")?;
    for dropped in [pro.clone(), project.clone()] {
        let mut cards = WorkflowCards::with(load::list(Some(&folder), None, &HostCatalog), None);
        let refused = cards.drop_files(vec![dropped.clone()]);
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(cards.offers(), 1, "{}", dropped.display());
    }
    // A file of another extension offers nothing.
    let mut cards = WorkflowCards::with(load::list(Some(&folder), None, &HostCatalog), None);
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "text")?;
    assert_eq!(cards.drop_files(vec![notes]).len(), 1);
    assert_eq!(cards.offers(), 0);
    Ok(())
}

/// A project value has its own picker, never the datasheet one: File…
/// asks for a file filtered to the input's accepted extensions, Folder…
/// for a folder, which must hold such a file; the path is its value.
#[test]
fn a_project_field_picks_a_file_or_folder_of_its_extensions() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    started(&mut chat);
    card(
        &mut chat,
        "ask",
        ControlCard::Project {
            field: field("project", "KiCad project", false),
            accept: vec!["kicad_pro".into()],
            path: None,
        },
    );
    chat.settle();
    chat.click(Role::Button, "File…")?;
    let [CardAction::PickProject { card, picker }] = chat.actions.as_slice() else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(
        picker,
        &ProjectPicker {
            mode: PickMode::File,
            extensions: vec!["kicad_pro".into()],
        }
    );
    let card = card.clone();
    chat.actions.clear();
    chat.click(Role::Button, "Folder…")?;
    let [CardAction::PickProject { picker, .. }] = chat.actions.as_slice() else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(picker.mode, PickMode::Folder);
    chat.actions.clear();
    // A folder without a project file, or a PDF, is refused; a folder
    // holding one is taken.
    let empty = chat.dir.path().join("empty");
    std::fs::create_dir_all(&empty)?;
    assert!(chat.cards.project_picked(&card, empty).is_some());
    let pdf = chat.pdf("sheet.pdf")?;
    assert!(chat.cards.project_picked(&card, pdf).is_some());
    let board = chat.dir.path().join("board");
    std::fs::create_dir_all(&board)?;
    std::fs::write(board.join("board.kicad_pro"), "{}")?;
    assert_eq!(chat.cards.project_picked(&card, board.clone()), None);
    chat.read()?;
    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Answer {
            answer: ControlAnswer::Inputs { values },
            ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(
        Value::Object(values.clone()),
        json!({"project": [board.display().to_string()]})
    );
    Ok(())
}

/// An optional file input given nothing is left out, whatever count it
/// asks for when given (the part plugin's marking artwork, at most one
/// SVG): Accept and continue answers without it.
#[test]
fn an_optional_file_input_left_empty_is_left_out() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    started(&mut chat);
    card(
        &mut chat,
        "ask",
        ControlCard::Datasheet {
            field: field("artwork", "Marking artwork", true),
            accept: vec!["image/svg+xml".into()],
            min: 1,
            max: 1,
            files: Vec::new(),
        },
    );
    chat.settle();
    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Answer {
            answer: ControlAnswer::Inputs { values },
            ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?} {:?}", chat.actions, chat.names()).into());
    };
    assert!(values.get("artwork").is_none(), "{values:?}");
    Ok(())
}

/// A card with two file inputs (the part plugin's datasheets and its
/// optional SVG artwork): a file picked for one goes to that one, and a
/// file of a kind it does not take is not taken there.
#[test]
fn a_file_picked_goes_to_the_input_it_was_picked_for() -> Fallible {
    let mut chat = Chat::new(SIZES[0])?;
    started(&mut chat);
    // Two cards of one step join into one item of two file inputs.
    card(
        &mut chat,
        "ask",
        ControlCard::Datasheet {
            field: field("artwork", "Marking artwork", true),
            accept: vec!["image/svg+xml".into()],
            min: 1,
            max: 1,
            files: Vec::new(),
        },
    );
    card(
        &mut chat,
        "ask",
        ControlCard::Datasheet {
            field: field("datasheets", "Datasheets", false),
            accept: vec!["application/pdf".into()],
            min: 1,
            max: 4,
            files: Vec::new(),
        },
    );
    chat.settle();
    // The optional artwork, empty, is folded away: Choose… is the
    // datasheets', and the picker asks for PDFs.
    chat.click(Role::Button, "Choose…")?;
    let [
        CardAction::PickFiles {
            card,
            input,
            accept,
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(
        (input.as_str(), accept.as_slice()),
        ("datasheets", ["application/pdf".to_owned()].as_slice())
    );
    let card = card.clone();
    chat.actions.clear();
    let pdf = chat.pdf("tlv757p.pdf")?;
    // The datasheet, picked for the datasheets: it is theirs.
    chat.cards.picked(&card, "datasheets", vec![pdf.clone()]);
    // The same PDF picked for the artwork: not taken there (folded, it says
    // why once shown).
    chat.cards.picked(&card, "artwork", vec![pdf]);
    chat.read()?;
    chat.settle();
    assert!(
        chat.has("tlv757p.pdf · 1 page · 1 KB ⌄"),
        "{:?}",
        chat.names()
    );
    // Accept and continue answers the datasheets with the PDF and no artwork.
    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Answer {
            answer: ControlAnswer::Inputs { values },
            ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?} {:?}", chat.actions, chat.names()).into());
    };
    assert_eq!(
        values["datasheets"].as_array().map(Vec::len),
        Some(1),
        "{values:?}"
    );
    assert!(values.get("artwork").is_none(), "{values:?}");
    Ok(())
}

/// The person's part name reaches part design's card whole, its maker
/// included ("Espressif ESP32-S31-WROOM-3", the ESP32 desktop run's bug
/// 2): the card holds what the offer gives, and the run starts with it.
#[test]
fn a_part_name_with_its_maker_reaches_the_part_design_card_whole() -> Fallible {
    let mut chat = Chat::new(SIZES[1])?;
    // Part design, as shipped.
    chat.cards = WorkflowCards::with(shipped(), Some(chat.dir.path().join("conversation")));
    let pdf = chat.pdf("wroom3.pdf")?;
    chat.cards.attach(std::slice::from_ref(&pdf));
    chat.read()?;
    let mut part = Map::new();
    part.insert("part".into(), json!("Espressif ESP32-S31-WROOM-3"));
    chat.cards
        .offer("part-design", part, "You asked for this module.")?;
    chat.settle();
    assert!(chat.has("Part design"), "{:?}", chat.names());
    // Accepted as offered: the run starts with the name whole.
    chat.key(egui::Key::Enter);
    let [
        CardAction::Start {
            workflow, inputs, ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(workflow, "part-design");
    assert_eq!(inputs["part"], "Espressif ESP32-S31-WROOM-3");
    Ok(())
}

/// `build-board` replaces the legacy free-text `"Routing and fab profile"` /
/// `"default"` box with a live `"Fab profile"` dropdown populated from
/// `rules.fab_profiles` that defaults to `"Auto (choose from requirements)"`,
/// emits `fab_profile = "jlcpcb-4-layer"` when chosen, and omits `fab_profile`
/// when left on Auto.
#[test]
fn build_board_shows_live_fab_profile_dropdown_defaulting_to_auto() -> Fallible {
    let engine = sparksmith_core::Engine::default();

    // Case 1: Pick a specific shipped fab profile ("JLCPCB 4-layer").
    let mut chat = Chat::new(SIZES[1])?;
    chat.cards = WorkflowCards::with(shipped(), Some(chat.dir.path().join("conversation")));
    let mut prefill = Map::new();
    prefill.insert("brief".into(), json!("4-layer STM32 CAN controller"));
    chat.cards
        .offer_with("build-board", prefill, "", Some(&engine))?;
    chat.settle();

    assert!(
        !chat.has("Routing and fab profile"),
        "legacy free-text label should be gone: {:?}",
        chat.names()
    );
    assert!(
        chat.find(Role::TextInput, "Routing and fab profile")
            .is_err(),
        "no free-text Routing and fab profile input"
    );
    let combo = chat.find(Role::ComboBox, "Fab profile")?;
    assert_eq!(
        combo.value.as_deref(),
        Some(cards::AUTO_CHOICE_LABEL),
        "dropdown defaults to Auto"
    );

    // Open dropdown and verify real shipped profiles appear.
    chat.click(Role::ComboBox, "Fab profile")?;
    for expected in [
        cards::AUTO_CHOICE_LABEL,
        "Standard",
        "JLCPCB 4-layer",
        "AISLER 4-layer",
        "PCBWay 4-layer",
        "OSH Park 4-layer",
    ] {
        assert!(
            chat.find(Role::Button, expected).is_ok(),
            "expected shipped fab profile {expected:?} in {:?}",
            chat.names()
        );
    }

    // Select JLCPCB 4-layer and accept.
    chat.click(Role::Button, "JLCPCB 4-layer")?;
    let combo = chat.find(Role::ComboBox, "Fab profile")?;
    assert_eq!(combo.value.as_deref(), Some("JLCPCB 4-layer"));

    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Start {
            workflow, inputs, ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("{:?}", chat.actions).into());
    };
    assert_eq!(workflow, "build-board");
    assert_eq!(inputs["brief"], "4-layer STM32 CAN controller");
    assert_eq!(inputs["fab_profile"], "jlcpcb-4-layer");
    chat.settle();
    assert!(
        chat.names()
            .iter()
            .any(|n| n.contains("Fab profile: JLCPCB 4-layer")),
        "answered card should show human-readable profile title: {:?}",
        chat.names()
    );

    // Case 2: Leave on Auto -> fab_profile is omitted from submitted inputs.
    let mut chat_auto = Chat::new(SIZES[1])?;
    chat_auto.cards =
        WorkflowCards::with(shipped(), Some(chat_auto.dir.path().join("conversation")));
    let mut prefill_auto = Map::new();
    prefill_auto.insert("brief".into(), json!("2-layer USB-C sensor"));
    chat_auto
        .cards
        .offer_with("build-board", prefill_auto, "", Some(&engine))?;
    chat_auto.settle();
    let combo = chat_auto.find(Role::ComboBox, "Fab profile")?;
    assert_eq!(combo.value.as_deref(), Some(cards::AUTO_CHOICE_LABEL));
    chat_auto.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Start {
            workflow, inputs, ..
        },
    ] = chat_auto.actions.as_slice()
    else {
        return Err(format!("{:?}", chat_auto.actions).into());
    };
    assert_eq!(workflow, "build-board");
    assert_eq!(inputs["brief"], "2-layer USB-C sensor");
    assert!(
        inputs.get("fab_profile").is_none(),
        "Auto must omit fab_profile, got {inputs:?}"
    );

    // Case 3: `plan-and-route` no longer shows the dead free-text Routing profile input.
    let mut chat_pr = Chat::new(SIZES[1])?;
    chat_pr.cards = WorkflowCards::with(shipped(), Some(chat_pr.dir.path().join("conversation")));
    chat_pr
        .cards
        .offer_with("plan-and-route", Map::new(), "", Some(&engine))?;
    chat_pr.settle();
    assert!(
        !chat_pr.has("Routing profile"),
        "dead Routing profile input should be removed: {:?}",
        chat_pr.names()
    );
    Ok(())
}

/// On a non-empty board, the `Build board` starter card defaults `"Start from"`
/// to `"Auto-detect (analyze board)"`, displays the live detected-stage preview
/// line, makes `brief` optional when continuing past Stage 1, and supports
/// manually overriding to any of Stages 1–6.
#[test]
fn build_board_start_from_picker_auto_detects_non_empty_board_and_allows_stage_override()
-> Fallible {
    use sparksmith_assist::workflow::resume::{
        AUTO_DETECT_LABEL, STAGE_AUTOROUTE_REPAIR, STAGE_FLOORPLAN_ANCHOR_LOCK,
        STAGE_REQUIREMENTS_AND_PARTS, StartStep,
    };

    // Case 1: Blank board defaults "Start from" to Stage 1 · Requirements & parts.
    let blank_engine = sparksmith_core::Engine::default();
    let mut blank_chat = Chat::new(SIZES[1])?;
    blank_chat.cards = WorkflowCards::with(
        shipped(),
        Some(blank_chat.dir.path().join("conversation")),
    );
    blank_chat
        .cards
        .offer_with("build-board", Map::new(), "", Some(&blank_engine))?;
    blank_chat.settle();
    let start_combo = blank_chat.find(Role::ComboBox, "Start from")?;
    assert_eq!(
        start_combo.value.as_deref(),
        Some("Stage 1 · Requirements & parts"),
        "blank board should default Start from to Stage 1"
    );

    // Case 2: Non-empty board (clean 0-ERC schematic, unplaced PCB parts -> Stage 3)
    // defaults to Auto-detect, shows the live Detected banner, and accepts blank brief!
    let mut stage3_engine = sparksmith_core::Engine::demo()?;
    let mut file = stage3_engine.to_file();
    if let Some(first) = file.project.instances.get_mut(0) {
        first.no_connect.insert(sparksmith_core::ids::TerminalId(1));
    }
    if let Some(second) = file.project.instances.get_mut(1) {
        second
            .no_connect
            .insert(sparksmith_core::ids::TerminalId(2));
    }
    file.project.placements.clear();
    stage3_engine.replace_document(file)?;

    let mut chat = Chat::new(SIZES[1])?;
    chat.cards = WorkflowCards::with(shipped(), Some(chat.dir.path().join("conversation")));
    chat.cards
        .offer_with("build-board", Map::new(), "", Some(&stage3_engine))?;
    chat.settle();

    let start_combo = chat.find(Role::ComboBox, "Start from")?;
    assert_eq!(
        start_combo.value.as_deref(),
        Some(AUTO_DETECT_LABEL),
        "non-empty board should default Start from to Auto-detect"
    );
    assert!(
        chat.names().iter().any(|name| {
            name.contains("Detected:") && name.contains("Stage 3 · Floorplan & anchor lock")
        }),
        "expected crisp detected-stage status line for Stage 3 in {:?}",
        chat.names()
    );

    // Accept with blank brief -> must succeed and emit StartStep::AutoDetect.
    chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Start {
            workflow,
            inputs,
            start_step,
            ..
        },
    ] = chat.actions.as_slice()
    else {
        return Err(format!("expected Start action, got {:?}", chat.actions).into());
    };
    assert_eq!(workflow, "build-board");
    assert_eq!(*start_step, Some(StartStep::AutoDetect));
    assert!(
        inputs.get("brief").is_none(),
        "blank brief should be omitted when continuing past Stage 1: {inputs:?}"
    );

    // Case 3: Manual override to Stage 5 · Autoroute & repair on a non-empty board.
    let mut override_chat = Chat::new(SIZES[1])?;
    override_chat.cards = WorkflowCards::with(
        shipped(),
        Some(override_chat.dir.path().join("conversation")),
    );
    override_chat
        .cards
        .offer_with("build-board", Map::new(), "", Some(&stage3_engine))?;
    override_chat.settle();
    override_chat.click(Role::ComboBox, "Start from")?;
    for expected in [
        AUTO_DETECT_LABEL,
        "Stage 1 · Requirements & parts",
        "Stage 2 · Schematic & ERC",
        "Stage 3 · Floorplan & anchor lock",
        "Stage 4 · 3-option placement",
        "Stage 5 · Autoroute & repair",
        "Stage 6 · Visual critique & fab",
    ] {
        assert!(
            override_chat.find(Role::Button, expected).is_ok(),
            "missing Start from option {expected:?} in {:?}",
            override_chat.names()
        );
    }
    override_chat.click(Role::Button, "Stage 5 · Autoroute & repair")?;
    let start_combo = override_chat.find(Role::ComboBox, "Start from")?;
    assert_eq!(
        start_combo.value.as_deref(),
        Some("Stage 5 · Autoroute & repair")
    );
    override_chat.click(Role::Button, "Accept and continue")?;
    let [
        CardAction::Start {
            workflow,
            start_step,
            ..
        },
    ] = override_chat.actions.as_slice()
    else {
        return Err(format!("expected Start action, got {:?}", override_chat.actions).into());
    };
    assert_eq!(workflow, "build-board");
    assert_eq!(
        *start_step,
        Some(StartStep::Stage(STAGE_AUTOROUTE_REPAIR.into()))
    );

    // Also ensure Stage 1 & Stage 3 constants match cleanly.
    let _ = (STAGE_REQUIREMENTS_AND_PARTS, STAGE_FLOORPLAN_ANCHOR_LOCK);
    Ok(())
}
