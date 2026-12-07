//! A command that needs a generator waits off the window's thread, and
//! Stop ends the wait.
use super::ax_harness::{Ax, Fallible};
use super::*;
use crate::generators::{self, MakeRequest};
use sparksmith_automation::session::generators::Deferred;
use sparksmith_core::library::generated::GeneratorScope;

/// The window on its own runtime, and a command that makes a part, not yet
/// made there.
fn window() -> Fallible<(Ax, Operation)> {
    let ax = Ax::new(Workspace::Schematic)?;
    let request = MakeRequest {
        generator: "chip".into(),
        preset: Some("resistor-0603".into()),
        params: Default::default(),
        name: None,
        values: Vec::new(),
    };
    let into = generators::Into::Part(GeneratorScope::Component);
    // The operation is made on a fork with a pool of its own, so the
    // window's runtime has no answer for it yet and the command waits.
    let mut fork = ax.app.engine.fork();
    fork.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let operation = generators::command(&fork, &request, into)?;
    Ok((ax, operation))
}

#[test]
fn a_command_waits_for_its_generator_and_then_runs() -> Fallible {
    let (mut ax, operation) = window()?;
    let ctx = ax.ctx.clone();
    let before = ax.app.engine.revision();
    ax.app.apply(&ctx, Origin::Command, Some(operation));
    assert_eq!(ax.app.engine.revision(), before);
    assert_eq!(ax.app.stoppable(), Some("Waiting for a generator\u{2026}"));
    // A call may meet a second generator call: it waits again.
    while ax.app.generators.is_waiting() {
        ax.app.serve_generator_wait(&ctx);
        std::thread::yield_now();
    }
    assert_eq!(ax.app.engine.revision(), before + 1);
    assert_eq!(ax.app.stoppable(), None);
    Ok(())
}

#[test]
fn stop_ends_the_wait_and_the_next_command_runs() -> Fallible {
    let (mut ax, operation) = window()?;
    let ctx = ax.ctx.clone();
    let document = ax.app.engine.document().clone();
    let before = ax.app.engine.revision();
    ax.app.apply(&ctx, Origin::Command, Some(operation.clone()));
    ax.app.stop_work(&ctx);
    assert!(!ax.app.generators.is_waiting());
    assert_eq!(Deferred::waiting(&ax.app.generators.runtime), 0);
    assert_eq!(ax.app.engine.revision(), before);
    assert_eq!(*ax.app.engine.document(), document);
    ax.app.apply(&ctx, Origin::Command, Some(operation));
    while ax.app.generators.is_waiting() {
        ax.app.serve_generator_wait(&ctx);
        std::thread::yield_now();
    }
    assert_eq!(ax.app.engine.revision(), before + 1);
    Ok(())
}

/// The person's confirmed change in "My parts" goes through the session's
/// front door, as an agent's would: met with the online library still
/// answering, it waits off the window's thread and then runs, once.
#[test]
fn a_part_change_runs_through_the_session_once_answered() -> Fallible {
    use crate::online_library::PartAction;
    use sparksmith_automation::session::online::{
        EntryId, OnlineAccount, OnlineReport, OnlineSource, SignOut, Visibility,
    };
    use sparksmith_core::ids::{LibraryId, Revision, SourceLineageId};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Registry(Mutex<Vec<(String, Visibility)>>);
    impl OnlineSource for Registry {
        fn name(&self) -> String {
            "parts.test".into()
        }
        fn search(&self, _: &str, _: usize) -> Result<OnlineReport, String> {
            Ok(OnlineReport::default())
        }
        fn bundle(
            &self,
            _: LibraryId,
            _: SourceLineageId,
            _: Option<Revision>,
        ) -> Result<Option<sparksmith_core::library::bundle::Bundle>, String> {
            Ok(None)
        }
        fn account(&self) -> Result<OnlineAccount, String> {
            Ok(OnlineAccount::default())
        }
        fn sign_out(&self) -> Result<SignOut, String> {
            Ok(SignOut::default())
        }
        fn set_visibility(&self, id: &EntryId, visibility: Visibility) -> Result<(), String> {
            let mut changed = self.0.lock().map_err(|e| e.to_string())?;
            changed.push((id.to_string(), visibility));
            Ok(())
        }
    }
    let mut ax = Ax::new(Workspace::Schematic)?;
    let ctx = ax.ctx.clone();
    let registry = Arc::new(Registry::default());
    let online = ax
        .app
        .generators
        .online
        .source(registry.clone() as Arc<dyn OnlineSource>);
    ax.app.assistant.session.set_online(Some(online));
    ax.app
        .run_part_call(PartAction::MakePublic("maker/ex-private".into()).call());
    assert!(
        ax.app.generators.is_waiting(),
        "the window's thread never waits"
    );
    while ax.app.generators.is_waiting() {
        ax.app.serve_generator_wait(&ctx);
        std::thread::yield_now();
    }
    let changed = registry.0.lock().map(|c| c.clone()).unwrap_or_default();
    assert_eq!(
        changed,
        vec![("maker/ex-private".to_owned(), Visibility::Public)]
    );
    Ok(())
}
