//! Before drafting the Part, bind each rated quantity to a printed passage.
//! The engine dry run resolves the actual field revisions, units and bounds.
use crate::{Phase, State, answer, ask, decision, decoded, json, text_map, verified};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Candidate, Confidence, Evidence, Refusal, Request, Source, Status,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Ratings {
    text: String,
    rows: Vec<Rating>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
struct Rating {
    field: String,
    meaning: String,
    value: String,
    label: String,
    page: u32,
    quote: String,
}

pub fn start(state: &mut State) -> Vec<Request> {
    state.ratings = Ratings::default();
    if !valid_title(&state.pages.document) {
        return omit(state, "The document has no usable filename to cite.");
    }
    let next = if state.pages.ratings.is_empty() {
        "pub-part"
    } else {
        "ratings-read"
    };
    ask(state, next, Phase::PartDraft)
}

fn title(document: &str) -> &str {
    document
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
}

fn valid_title(document: &str) -> bool {
    let title = title(document);
    !title.is_empty() && title.len() <= 256 && !title.chars().any(char::is_control)
}

pub fn draft_params(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct DraftPart<'a> {
        component: u64,
        manufacturer: &'a str,
        mpn: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        datasheet: Option<Sheet<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Sheet<'a> {
        title: &'a str,
        ratings: Vec<Spec<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Spec<'a> {
        field: &'a str,
        meaning: &'a str,
        value: &'a str,
    }
    let title = title(&state.pages.document);
    json(&DraftPart {
        component: state.root_id,
        manufacturer: &state.manufacturer,
        mpn: &state.mpn,
        datasheet: valid_title(&state.pages.document).then(|| Sheet {
            title,
            ratings: state
                .ratings
                .rows
                .iter()
                .map(|r| Spec {
                    field: &r.field,
                    meaning: &r.meaning,
                    value: &r.value,
                })
                .collect(),
        }),
    })
}

pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    Some(match what {
        "ratings-read" => Request::Call {
            id,
            entry: "assist.document_text".into(),
            params: text_map(&[
                ("document", state.pages.document.clone()),
                (
                    "pages",
                    state
                        .pages
                        .ratings
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ]),
            want: Vec::new(),
            dry_run: false,
        },
        "ratings-model" => Request::Model {
            id,
            prompt: "ratings".into(),
            values: text_map(&[("part", format!("{} {}", state.manufacturer, state.mpn))]),
            context: vec![state.ratings.text.clone()],
            schema: "ratings".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "ratings-cite" => Request::Data {
            id,
            file: state.ratings.text.clone(),
            want: vec!["/text".into()],
        },
        "ratings-check" => Request::Call {
            id,
            entry: "library.draft_part".into(),
            params: draft_params(state),
            want: Vec::new(),
            dry_run: true,
        },
        _ => return None,
    })
}

pub(super) fn omit(state: &mut State, why: &str) -> Vec<Request> {
    state.ratings = Ratings::default();
    state.flag(
        "ratings.omitted",
        None,
        crate::pins::cut(format!("Ratings omitted. {why}")),
    );
    ask(state, "pub-part", Phase::PartDraft)
}

pub fn modelled(state: &mut State, answers: &[String], _said: String) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        ratings: Vec<Rating>,
    }
    let Some(read) = answers
        .first()
        .and_then(|s| decoded::<Read>(s, "the ratings").ok())
    else {
        return omit(state, "The model response could not be read.");
    };
    if read.ratings.is_empty() {
        return omit(state, "No unambiguous single quantities were found.");
    }
    if read.ratings.len() > 8
        || read.ratings.iter().any(|r| {
            r.field.len() > 64
                || r.label.len() > 64
                || r.value.len() > 32
                || r.quote.len() > 200
                || !matches!(r.meaning.as_str(), "minimum_rating" | "exact_nominal")
        })
    {
        return omit(
            state,
            "The response exceeds the rating limits or uses an unknown comparison.",
        );
    }
    state.ratings.rows = read.ratings;
    ask(state, "ratings-cite", Phase::PartDraft)
}

// Check boundaries on the source itself, so a truncated quote cannot
// turn -13.3 V into 3.3 V or 500 mAh into 500 mA.
fn cited(row: &Rating, page: &str, mpn: &str) -> bool {
    // A replacement may exceed a required current rating. A higher
    // fixed output voltage is not interchangeable with the requested one.
    let comparison = match row.field.as_str() {
        "Resistance" | "Capacitance" | "Inductance" | "Frequency" | "Output voltage"
        | "Input voltage" => "exact_nominal",
        "Rated current"
        | "Rated power"
        | "Rated voltage"
        | "Drain-source voltage (VDS)"
        | "Saturation current" => "minimum_rating",
        _ => return false,
    };
    if row.meaning != comparison
        || row.label.trim().is_empty()
        || row.field.trim().is_empty()
        || !row.label.chars().any(char::is_alphabetic)
        || !row.quote.contains(&row.label)
        || row.value.contains(row.label.trim())
        || row.label.contains(&row.value)
        || row.value.trim() != row.value
        || !row.value.chars().any(|c| c.is_ascii_digit())
        || !row.value.chars().any(char::is_alphabetic)
    {
        return false;
    }
    // A clipped quote may hide another variant, limit or test condition.
    // Require one number on the complete source line. The selected order
    // code may itself contain digits, but must be a whole token.
    page.lines()
        .filter(|line| line.contains(&row.quote))
        .any(|line| {
            let single = |side: &str| {
                side.split_whitespace().all(|word| {
                    word.trim_matches(['(', ')', ':', ',', ';']) == mpn
                        || !word.chars().any(|c| c.is_ascii_digit())
                })
            };
            let Some((left, right)) = line.split_once(&row.value) else {
                return false;
            };
            single(left)
                && single(right)
                && row.quote.contains(&row.value)
                && !left.ends_with(char::is_alphanumeric)
                && !left
                    .trim_end()
                    .ends_with(['-', '−', '+', '.', '±', '–', '<', '>', '≤', '≥'])
                && !right.starts_with(char::is_alphanumeric)
                && !right.starts_with(['/', '%'])
        })
}

pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
) -> Vec<Request> {
    if let Some(refusal) = refusal {
        return omit(state, &refusal.message);
    }
    match what {
        "ratings-read" => {
            state.ratings.text = handle;
            ask(state, "ratings-model", Phase::PartDraft)
        }
        "ratings-cite" => {
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Text {
                #[serde(rename = "/text")]
                text: String,
            }
            let Ok(page) = decoded::<Text>(view, "the ratings pages") else {
                return omit(state, "The source pages could not be read.");
            };
            let pages = crate::rules::sections(&page.text);
            let rows = core::mem::take(&mut state.ratings.rows);
            state.ratings.text.clear();
            for row in &rows {
                if state.pages.ratings.contains(&row.page)
                    && rows.iter().filter(|r| r.field == row.field).count() == 1
                    && pages
                        .get(&row.page)
                        .is_some_and(|p| cited(row, p, &state.mpn))
                {
                    state.ratings.rows.push(row.clone());
                }
            }
            if state.ratings.rows.is_empty() {
                return omit(state, "No unique rating passed the printed evidence check.");
            }
            if rows.len() != state.ratings.rows.len() {
                state.flag(
                    "ratings.incomplete",
                    None,
                    "Some ratings were ambiguous or lacked printed evidence and were omitted."
                        .into(),
                );
            }
            ask(state, "ratings-check", Phase::PartDraft)
        }
        "ratings-check" => {
            let decisions = state
                .ratings
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let mut d = decision(
                        &format!("part.rating.{}", i + 1),
                        "part.rating",
                        crate::pins::cut(format!("What is the {} for {}?", row.field, state.mpn)),
                        answer(
                            &row.value,
                            "model",
                            format!("{} ({}) on page {}", row.label, row.meaning, row.page),
                            vec![verified("printed-on-page", true, "")],
                            Confidence::Medium,
                        ),
                        Status::Settled,
                    );
                    d.candidates.push(Candidate {
                        title: format!("{} {}", row.field, row.value),
                        evidence: vec![Evidence {
                            source: Source::Document,
                            reference: state.pages.document.clone(),
                            page: row.page,
                            location: row.label.clone(),
                            quote: row.quote.clone(),
                        }],
                        value: row.value.clone(),
                    });
                    d
                })
                .collect();
            let mut requests = vec![Request::Record { decisions }];
            requests.extend(ask(state, "pub-part", Phase::PartDraft));
            requests
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_printed_value_and_label_required() {
        let row = Rating {
            field: "Output voltage".into(),
            meaning: "exact_nominal".into(),
            value: "3.3 V".into(),
            label: "Output".into(),
            page: 2,
            quote: "Output 3.3 V".into(),
        };
        assert!(cited(&row, "EXR-6 Fixed Output 3.3 V", "EXR-6"));
        let mut wrong = row.clone();
        wrong.meaning = "minimum_rating".into();
        assert!(!cited(&wrong, "EXR-6 Fixed Output 3.3 V", "EXR-6"));
        for bad in [
            "EXR-5 Output 3.3 V",
            "Output 3.3 V at 20 °C",
            "Output 3.3 V / 5 V",
            "1.5 V Output 3.3 V",
            "Output 13.3 V",
            "Output 3.3 Vpp",
            "Output 3.3 mV",
            "Input 3.3 V",
        ] {
            assert!(!cited(&row, bad, "EXR-6"));
        }
        let negative = Rating {
            quote: "Output − 3.3 V".into(),
            ..row
        };
        assert!(!cited(&negative, "Output − 3.3 V", "EXR-6"));
    }

    #[test]
    fn cite_filename_without_local_paths_or_query_strings() {
        assert_eq!(title("C:\\Private\\EX.pdf"), "EX.pdf");
        assert_eq!(title("/home/local/EX.pdf?token=private"), "EX.pdf");
    }

    #[test]
    fn only_a_cited_and_validated_quantity_reaches_the_part() -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("EXR-6")?;
        state.open.clear();
        state.pages.document = "EXR.pdf".into();
        state.pages.ratings = vec![2];
        state.mpn = "EXR-6".into();
        state.manufacturer = "Exemplar".into();
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc1".into(),
            cut: false,
            revision: None,
            refusal: None,
        };
        let request = start(&mut state);
        let [Request::Call { id, entry, .. }] = request.as_slice() else {
            return Err("missing pages request".into());
        };
        assert_eq!(entry, "assist.document_text");
        let (state, request) = step(Some(state), reply(*id, "{}"))?;
        let [Request::Model { id, prompt, .. }] = request.as_slice() else {
            return Err("missing model request".into());
        };
        assert_eq!(prompt, "ratings");
        let (state,request) = step(Some(state), Event::Model {
            id:*id,
            answers:vec![r#"{"ratings":[{"field":"Rated current","label":"Continuous","meaning":"minimum_rating","page":2,"quote":"Continuous 500 mA","value":"500 mA"},{"field":"Rated voltage","label":"Supply","meaning":"minimum_rating","page":2,"quote":"Supply 5 V","value":"5 V"}]}"#.into()],
            handles:vec!["answer".into()], refusals:Vec::new(), usage:Default::default(), samples:Vec::new(),
        })?;
        let [Request::Data { id, .. }] = request.as_slice() else {
            return Err("missing evidence request".into());
        };
        let (state, request) = step(
            Some(state),
            reply(
                *id,
                r#"{"/text":"=== page 2 ===\nContinuous 500 mA\nSupply 15 V"}"#,
            ),
        )?;
        let [
            Request::Call {
                id,
                params,
                dry_run: true,
                ..
            },
        ] = request.as_slice()
        else {
            return Err("missing engine check".into());
        };
        assert!(params.contains("500 mA") && !params.contains("Rated voltage"));
        assert!(!params.contains("quote"));
        let (_, actual) = step(Some(state), reply(*id, "{}"))?;
        let [
            Request::Record { decisions },
            Request::Call {
                params: write,
                entry,
                dry_run: false,
                ..
            },
        ] = actual.as_slice()
        else {
            return Err("missing Part write".into());
        };
        assert_eq!(entry, "library.draft_part");
        assert_eq!(params, write);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].candidates[0].evidence[0].page, 2);
        Ok(())
    }

    #[test]
    fn reference_survives_without_ratings() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.pages.document = "EXR.pdf".into();
        let request = start(&mut state);
        let [
            Request::Call {
                params,
                entry,
                dry_run: false,
                ..
            },
        ] = request.as_slice()
        else {
            return Err("missing Part write".into());
        };
        assert_eq!(entry, "library.draft_part");
        assert!(params.contains(r#""title":"EXR.pdf""#));
        assert!(params.contains(r#""ratings":[]"#));
        Ok(())
    }
}
