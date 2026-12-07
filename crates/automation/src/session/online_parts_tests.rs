//! `library.my_parts`, `library.set_part_visibility` and
//! `library.withdraw_part` through the front door, against a host that
//! keeps one account's parts.
use super::*;
use crate::front::{Answer, Asker, Call, CallCx, NoOne, Principal, Surface};
use crate::gate::{Grant, Mode, Question};
use crate::session::online::{Gate, MyParts, OnlineAccount, OnlinePart, OnlineReport, SignOut};
use sparksmith_core::Engine;
use sparksmith_core::ids::{LibraryId, Revision, SourceLineageId};
use sparksmith_core::library::bundle::Bundle;
use std::sync::{Arc, Mutex};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

/// A registry holding one private and one public part of the account.
struct Parts(Mutex<Vec<OnlinePart>>);

impl Parts {
    fn new() -> Arc<Self> {
        let part = |id: &str, visibility| OnlinePart {
            id: id.into(),
            version: "1.0.0".into(),
            title: "Resistor".into(),
            visibility,
            gate: Gate::Passed,
            findings: Vec::new(),
            trust: None,
            moderation: None,
        };
        Arc::new(Self(Mutex::new(vec![
            part("maker/ex-private", Visibility::Private),
            part("maker/ex-public", Visibility::Public),
        ])))
    }

    fn part(&self, id: &str) -> Option<OnlinePart> {
        self.0.lock().ok()?.iter().find(|p| p.id == id).cloned()
    }
}

impl OnlineSource for Parts {
    fn name(&self) -> String {
        "parts.test".into()
    }
    fn search(&self, _: &str, _: usize) -> std::result::Result<OnlineReport, String> {
        Ok(OnlineReport::default())
    }
    fn bundle(
        &self,
        _: LibraryId,
        _: SourceLineageId,
        _: Option<Revision>,
    ) -> std::result::Result<Option<Bundle>, String> {
        Ok(None)
    }
    fn account(&self) -> std::result::Result<OnlineAccount, String> {
        Ok(OnlineAccount::default())
    }
    fn sign_out(&self) -> std::result::Result<SignOut, String> {
        Ok(SignOut::default())
    }
    fn my_parts(&self) -> std::result::Result<MyParts, String> {
        let parts = self.0.lock().map_err(|e| e.to_string())?.clone();
        Ok(MyParts {
            total: parts.len(),
            parts,
            offline: None,
        })
    }
    fn set_visibility(
        &self,
        id: &EntryId,
        visibility: Visibility,
    ) -> std::result::Result<(), String> {
        let mut parts = self.0.lock().map_err(|e| e.to_string())?;
        let part = parts
            .iter_mut()
            .find(|p| p.id == id.to_string())
            .ok_or("no such entry")?;
        if part.visibility == Visibility::Public {
            return Err("A public part stays public. Withdraw it instead.".into());
        }
        part.visibility = visibility;
        Ok(())
    }
    fn withdraw(&self, id: &EntryId) -> std::result::Result<(), String> {
        let mut parts = self.0.lock().map_err(|e| e.to_string())?;
        let part = parts
            .iter_mut()
            .find(|p| p.id == id.to_string())
            .ok_or("no such entry")?;
        part.moderation = Some(crate::session::online::Moderation::Withdrawn);
        Ok(())
    }
}

fn session(parts: &Arc<Parts>) -> std::result::Result<Session, Box<dyn std::error::Error>> {
    let mut session = Session::new(Engine::demo()?);
    session.set_online(Some(parts.clone() as Arc<dyn OnlineSource>));
    Ok(session)
}

fn call(entry: &str, params: serde_json::Value) -> Call {
    Call {
        entry: entry.into(),
        params,
        project: None,
        expected_revision: None,
        dry_run: false,
        confirm: None,
        turn: None,
        job: false,
    }
}

fn as_person(
    session: &mut Session,
    call: Call,
) -> std::result::Result<Value, Box<sparksmith_generator_abi::surface::Error>> {
    session.call(
        CallCx {
            who: Principal::Person,
            asker: &mut NoOne,
            verbose: false,
            window: None,
        },
        call,
    )
}

/// The list names each part's visibility, gate state and trust; the
/// person's change of one goes to the registry and shows in the next list.
#[test]
fn my_parts_lists_and_the_person_changes_them() -> TestResult {
    let parts = Parts::new();
    let mut session = session(&parts)?;
    let listed = as_person(&mut session, call("library.my_parts", json!({})))
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(listed["registry"], "parts.test");
    assert_eq!(listed["total"], 2);
    assert_eq!(listed["parts"][0]["id"], "maker/ex-private");
    assert_eq!(listed["parts"][0]["visibility"], "private");
    assert_eq!(listed["parts"][0]["gate"], "passed");

    let made = as_person(
        &mut session,
        call(
            "library.set_part_visibility",
            json!({"id": "maker/ex-private", "visibility": "public"}),
        ),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(made["visibility"], "public");
    assert_eq!(
        parts.part("maker/ex-private").map(|p| p.visibility),
        Some(Visibility::Public)
    );
    let withdrawn = as_person(
        &mut session,
        call("library.withdraw_part", json!({"id": "maker/ex-public"})),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(withdrawn["withdrawn"], true);
    assert!(
        parts
            .part("maker/ex-public")
            .is_some_and(|p| p.moderation.is_some())
    );
    Ok(())
}

/// Only private to public is offered; the registry's refusal comes back in
/// its words; without a registry each entry is refused.
#[test]
fn refusals_are_said_and_change_nothing() -> TestResult {
    let parts = Parts::new();
    let mut session = session(&parts)?;
    let Err(error) = as_person(
        &mut session,
        call(
            "library.set_part_visibility",
            json!({"id": "maker/ex-public", "visibility": "private"}),
        ),
    ) else {
        return Err("a public part was made private".into());
    };
    assert!(
        error.message.contains("Only making a private part public"),
        "{error:?}"
    );
    let Err(error) = as_person(
        &mut session,
        call(
            "library.set_part_visibility",
            json!({"id": "maker/ex-public", "visibility": "public"}),
        ),
    ) else {
        return Err("the registry's refusal was lost".into());
    };
    assert!(
        error.message.contains("A public part stays public"),
        "{error:?}"
    );
    assert_eq!(
        parts.part("maker/ex-public").map(|p| p.visibility),
        Some(Visibility::Public)
    );

    let mut bare = Session::new(Engine::demo()?);
    for (entry, params) in [
        ("library.my_parts", json!({})),
        ("library.withdraw_part", json!({"id": "maker/ex-public"})),
    ] {
        let Err(error) = as_person(&mut bare, call(entry, params)) else {
            return Err(format!("{entry} ran without a registry").into());
        };
        assert!(error.message.contains("no online registry"), "{error:?}");
    }
    Ok(())
}

/// An agent's change asks the person in the same plain words the window
/// shows; Deny changes nothing. Reading the list asks no one.
#[test]
fn an_agent_asks_the_person_in_plain_words() -> TestResult {
    struct Keeps(Vec<Question>);
    impl Asker for Keeps {
        fn ask(&mut self, question: &Question) -> Answer {
            self.0.push(question.clone());
            Answer::Deny
        }
    }
    let parts = Parts::new();
    let mut session = session(&parts)?;
    let grant = Grant::new(Mode::AutoAllowEdits, []);
    let mut asker = Keeps(Vec::new());
    let agent = |session: &mut Session, asker: &mut Keeps, call: Call| {
        session.call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker,
                verbose: false,
                window: None,
            },
            call,
        )
    };
    agent(
        &mut session,
        &mut asker,
        call("library.my_parts", json!({})),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(asker.0.is_empty(), "reading the list asks no one");
    for (entry, params, words) in [
        (
            "library.set_part_visibility",
            json!({"id": "maker/ex-private", "visibility": "public"}),
            make_public_words("maker/ex-private", "parts.test"),
        ),
        (
            "library.withdraw_part",
            json!({"id": "maker/ex-public"}),
            withdraw_words("maker/ex-public", "parts.test"),
        ),
    ] {
        let Err(error) = agent(&mut session, &mut asker, call(entry, params)) else {
            return Err(format!("{entry} ran without the person").into());
        };
        assert_eq!(error.code, "gate.denied");
        assert_eq!(asker.0.last().map(|q| q.why.clone()), Some(words));
    }
    assert_eq!(
        parts.part("maker/ex-private").map(|p| p.visibility),
        Some(Visibility::Private)
    );
    assert!(
        parts
            .part("maker/ex-public")
            .is_some_and(|p| p.moderation.is_none())
    );
    Ok(())
}
