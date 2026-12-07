//! `library.publish_to_registry` through the front door against a host
//! that records what it would upload: the bundle and manifest it builds,
//! the origins it records, its dry run, the words the person is asked in
//! and refusals that change nothing.
use super::*;
use crate::front::{Answer, Asker, Call, CallCx, NoOne, Principal, Surface};
use crate::gate::{Grant, Mode, Question};
use crate::session::online::{Gate, OnlineAccount, OnlinePart, OnlineReport, Publishing, SignOut};
use sparksmith_core::Engine;
use sparksmith_core::ids::Revision;
use std::sync::{Arc, Mutex};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const REGISTRY: LibraryId = LibraryId(0xbeef);

/// A registry that keeps what it is sent, or refuses with `refusal`.
#[derive(Default)]
struct Uploads {
    sent: Mutex<Vec<Publication>>,
    refusal: Option<String>,
}

impl Uploads {
    fn sent(&self) -> Vec<Publication> {
        self.sent.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl OnlineSource for Uploads {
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
        Ok(OnlineAccount {
            signed_in: true,
            ..OnlineAccount::default()
        })
    }
    fn sign_out(&self) -> std::result::Result<SignOut, String> {
        Ok(SignOut::default())
    }
    fn publishing(
        &self,
        chosen: Option<&PublisherSlug>,
    ) -> std::result::Result<Publishing, String> {
        let publisher = match chosen {
            Some(chosen) => chosen.clone(),
            None => PublisherSlug::parse("maker").ok_or("no slug")?,
        };
        Ok(Publishing {
            library: REGISTRY,
            publisher,
        })
    }
    fn publish(&self, publication: Publication) -> std::result::Result<OnlinePart, String> {
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        let part = OnlinePart {
            id: publication.manifest.id.to_string(),
            version: publication.manifest.version.to_string(),
            title: publication.manifest.title.to_string(),
            visibility: publication.visibility,
            gate: Gate::Queued,
            findings: Vec::new(),
            trust: None,
            moderation: None,
        };
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(publication);
        }
        Ok(part)
    }
}

/// A demo session with `uploads` as its registry, and its first published
/// component.
fn session(
    uploads: &Arc<Uploads>,
) -> std::result::Result<(Session, DefinitionRef), Box<dyn std::error::Error>> {
    let mut session = Session::new(Engine::demo()?);
    let component = session
        .engine()
        .project()
        .library
        .latest_components()
        .first()
        .map(|c| DefinitionRef {
            kind: DefinitionKind::Component,
            id: c.id,
            revision: c.revision,
        })
        .ok_or("the demo has no component")?;
    session.set_online(Some(uploads.clone() as Arc<dyn OnlineSource>));
    Ok((session, component))
}

fn params(root: DefinitionRef, revision: u64, visibility: &str) -> Value {
    json!({
        "expected_revision": revision,
        "root": root,
        "name": "demo-part",
        "version": "1.0.0",
        "visibility": visibility,
    })
}

fn call(params: Value, revision: u64, dry_run: bool) -> Call {
    Call {
        entry: "library.publish_to_registry".into(),
        params,
        project: None,
        expected_revision: Some(revision),
        dry_run,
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

/// The upload carries the closure as `library.promote_preview` builds it
/// for the registry's library, a manifest that names exactly it with the
/// default licence and the account's publisher; then the origins are
/// recorded in one undo step, and the reply carries the registry's row.
#[test]
fn publishing_uploads_the_bundle_and_its_manifest_and_records_the_origins() -> TestResult {
    let uploads = Arc::new(Uploads::default());
    let (mut session, root) = session(&uploads)?;
    let revision = session.engine().revision();
    let reply = as_person(
        &mut session,
        call(params(root, revision, "public"), revision, false),
    )
    .map_err(|e| format!("{e:?}"))?;
    let sent = uploads.sent();
    let [publication] = sent.as_slice() else {
        return Err(format!("expected one upload, got {}", sent.len()).into());
    };
    let manifest = &publication.manifest;
    assert_eq!(manifest.id.to_string(), "maker/demo-part");
    assert_eq!(manifest.version.to_string(), "1.0.0");
    assert_eq!(manifest.licence.as_str(), DEFAULT_LICENCE);
    assert_eq!(publication.visibility, Visibility::Public);
    assert_eq!(publication.bundle.library, REGISTRY);
    manifest.check_content(&publication.bundle)?;
    bundle::validate_bundle(&publication.bundle)?;
    assert_eq!(reply["registry"]["id"], "maker/demo-part", "{reply}");
    assert_eq!(reply["registry"]["gate"], "queued", "{reply}");
    assert_eq!(reply["digest"], manifest.digest()?.to_string());
    assert_eq!(session.engine().revision(), revision + 1, "one undo step");
    let origins = &session.engine().project().library.origins;
    assert!(
        origins
            .iter()
            .any(|o| o.origin.library == REGISTRY
                && o.origin.lineage == publication.bundle.root.lineage),
        "the root records the registry as its origin"
    );

    // The next version of the entry keeps its lineage.
    let revision = session.engine().revision();
    let mut next = params(root, revision, "public");
    next["version"] = json!("1.0.1");
    as_person(&mut session, call(next, revision, false)).map_err(|e| format!("{e:?}"))?;
    let sent = uploads.sent();
    let [first, second] = sent.as_slice() else {
        return Err(format!("expected two uploads, got {}", sent.len()).into());
    };
    assert_eq!(second.manifest.version.to_string(), "1.0.1");
    assert_eq!(second.bundle.root.lineage, first.bundle.root.lineage);
    Ok(())
}

/// Asked again for the same entry, the same bytes are built: a call the
/// window repeats after its wait uploads nothing new.
#[test]
fn the_same_entry_builds_the_same_manifest() -> TestResult {
    let mut digests = Vec::new();
    for _ in 0..2 {
        let uploads = Arc::new(Uploads::default());
        let (mut session, root) = session(&uploads)?;
        let revision = session.engine().revision();
        as_person(
            &mut session,
            call(params(root, revision, "private"), revision, false),
        )
        .map_err(|e| format!("{e:?}"))?;
        let sent = uploads.sent();
        let first = sent.first().ok_or("nothing uploaded")?;
        digests.push(first.manifest.digest()?);
    }
    assert_eq!(digests.first(), digests.last());
    Ok(())
}

/// A dry run checks the findings and says what publishing would do,
/// without the network and without a change.
#[test]
fn a_dry_run_says_what_publishing_would_do_and_uploads_nothing() -> TestResult {
    let uploads = Arc::new(Uploads::default());
    let (mut session, root) = session(&uploads)?;
    let revision = session.engine().revision();
    let reply = as_person(
        &mut session,
        call(params(root, revision, "public"), revision, true),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(reply["dry_run"], true, "{reply}");
    assert_eq!(reply["accepted"], true, "{reply}");
    let confirm = reply["confirm"].as_str().ok_or("no confirm")?;
    assert!(confirm.contains("public on parts.test"), "{confirm}");
    assert!(confirm.contains("MIT OR Apache-2.0"), "{confirm}");
    assert!(uploads.sent().is_empty());
    assert_eq!(session.engine().revision(), revision);
    Ok(())
}

/// An agent's call asks the person in words that say where the part goes
/// and who will see it; Deny uploads nothing and changes nothing.
#[test]
fn an_agent_asks_the_person_in_plain_words() -> TestResult {
    struct Keeps(Vec<Question>);
    impl Asker for Keeps {
        fn ask(&mut self, question: &Question) -> Answer {
            self.0.push(question.clone());
            Answer::Deny
        }
    }
    let uploads = Arc::new(Uploads::default());
    let (mut session, root) = session(&uploads)?;
    let revision = session.engine().revision();
    let grant = Grant::new(Mode::AutoAllowEdits, []);
    let mut asker = Keeps(Vec::new());
    for (visibility, words) in [
        ("public", "public on parts.test under MIT OR Apache-2.0"),
        ("private", "as a private part: only your account sees it"),
    ] {
        let refused = session.call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker: &mut asker,
                verbose: false,
                window: None,
            },
            call(params(root, revision, visibility), revision, false),
        );
        let Err(error) = refused else {
            return Err("published without the person".into());
        };
        assert_eq!(error.code, "gate.denied");
        let question = asker.0.last().ok_or("no question")?;
        assert!(question.why.contains(words), "{}", question.why);
    }
    assert!(uploads.sent().is_empty());
    assert_eq!(session.engine().revision(), revision);
    Ok(())
}

/// The registry's refusal comes back in its words and changes nothing; a
/// root that is no part is refused before anything is asked of it.
#[test]
fn refusals_change_nothing() -> TestResult {
    let refusal =
        "Your plan holds 25 private parts and all are used. Make one public or delete one.";
    let uploads = Arc::new(Uploads {
        refusal: Some(refusal.into()),
        ..Uploads::default()
    });
    let (mut session, root) = session(&uploads)?;
    let revision = session.engine().revision();
    let Err(error) = as_person(
        &mut session,
        call(params(root, revision, "private"), revision, false),
    ) else {
        return Err("a refused upload succeeded".into());
    };
    assert!(error.message.contains(refusal), "{error:?}");
    assert_eq!(session.engine().revision(), revision);
    assert!(
        !session
            .engine()
            .project()
            .library
            .origins
            .iter()
            .any(|o| o.origin.library == REGISTRY)
    );

    let symbol = session
        .engine()
        .project()
        .library
        .symbols
        .first()
        .map(|s| DefinitionRef {
            kind: DefinitionKind::Symbol,
            id: s.id,
            revision: s.revision,
        })
        .ok_or("the demo has no symbol")?;
    let Err(error) = as_person(
        &mut session,
        call(params(symbol, revision, "public"), revision, false),
    ) else {
        return Err("a symbol was published as an entry".into());
    };
    assert!(
        error
            .message
            .contains("only a component, a part or a package"),
        "{error:?}"
    );

    let mut bare = Session::new(Engine::demo()?);
    let revision = bare.engine().revision();
    let Err(error) = as_person(
        &mut bare,
        call(params(root, revision, "public"), revision, false),
    ) else {
        return Err("published without a registry".into());
    };
    assert!(error.message.contains("no online registry"), "{error:?}");
    Ok(())
}
