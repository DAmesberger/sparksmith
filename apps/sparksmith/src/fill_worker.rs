//! Copper fills refill off the UI thread. After every revision the worker
//! gets the project (a shared handle, no copy) and computes the fills whose
//! inputs changed (`layout::fill::compute_stale`): on open, after an edit,
//! after undo. The results go back with the revision they belong to and are
//! stored without an undo step (`Engine::store_fills`); a result for an
//! older revision is dropped, and the newer revision is already queued.
//! The worker keeps a cache of recent results, so undo and redo reuse
//! earlier copper instead of recomputing it.
//!
//! An explicit refill (the Refill buttons, `fill.refill`) is computed here
//! too ([`FillWorker::refill`]): its copper comes back for the app to
//! commit as one undoable `fill.store_all`. A refill whose revision moved
//! on while it ran is computed again on the current one.
use sparksmith_core::layout::fill::{FillCache, RefillTarget, compute_stale, refill};
use sparksmith_core::model::Project;
use sparksmith_core::model::fill::FilledCopper;
use sparksmith_core::{Engine, Id};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

type Computed = Result<Vec<(Id, FilledCopper)>, String>;

enum Job {
    /// Stale fills of one opening of the engine's, at a revision.
    Stale(u64, u64, Arc<Project>),
    /// Of one opening of the engine's, at a revision.
    Refill(u64, u64, Arc<Project>, RefillTarget),
}

enum Done {
    Stale(u64, u64, Computed),
    Refill(u64, u64, RefillTarget, Computed),
}

/// What one poll brought back.
#[derive(Debug, Default)]
pub struct Polled {
    /// Stale fills stored without an undo step.
    pub stored: usize,
    /// An explicit refill's copper for the current revision, to commit as
    /// one `fill.store_all`.
    pub refilled: Option<Vec<(Id, FilledCopper)>>,
    /// Any fill computation or storage failures observed during this poll.
    pub errors: Vec<String>,
}

pub struct FillWorker {
    jobs: Option<Sender<Job>>,
    results: Option<Receiver<Done>>,
    /// The last `(opening, revision)` sent to the worker.
    sent: Option<(u64, u64)>,
    /// The `(opening, revision)` whose failure was last reported, so it is said once.
    reported: Option<(u64, u64)>,
    /// The opening ([`Engine::opening`]) of the running explicit refill.
    refilling: Option<u64>,
}

impl FillWorker {
    pub fn start(ctx: egui::Context) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, results) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-fills".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut cache = FillCache::default();
                while let Ok(first) = inbox.recv() {
                    // Only the newest stale job matters; refills all run.
                    let mut stale = None;
                    let mut refills = Vec::new();
                    for job in std::iter::once(first).chain(inbox.try_iter()) {
                        match job {
                            Job::Stale(opening, revision, project) => {
                                stale = Some((opening, revision, project));
                            }
                            Job::Refill(opening, revision, project, target) => {
                                refills.push((opening, revision, project, target));
                            }
                        }
                    }
                    let mut done = Vec::new();
                    for (opening, revision, project, target) in refills {
                        let computed = refill(&project, target).map_err(|e| e.to_string());
                        done.push(Done::Refill(opening, revision, target, computed));
                    }
                    if let Some((opening, revision, project)) = stale {
                        let computed =
                            compute_stale(&project, &mut cache).map_err(|e| e.to_string());
                        done.push(Done::Stale(opening, revision, computed));
                    }
                    for d in done {
                        if outbox.send(d).is_err() {
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
            }));
        let (jobs, results) = match spawned {
            Ok(_) => (Some(jobs), Some(results)),
            // Without a thread fills stay as stored; `fill.refill` still works.
            Err(_) => (None, None),
        };
        Self {
            jobs,
            results,
            sent: None,
            reported: None,
            refilling: None,
        }
    }

    /// Whether explicit refills run here (the worker thread is up).
    pub fn available(&self) -> bool {
        self.jobs.is_some()
    }

    /// An explicit refill is running.
    pub fn refilling(&self) -> bool {
        self.refilling.is_some()
    }

    /// Compute `target`'s copper on `engine`'s current revision off the UI
    /// thread; [`Self::poll`] hands it back. Returns `false` when the
    /// worker is not running (the caller then applies `fill.refill`).
    pub fn refill(&mut self, engine: &Engine, target: RefillTarget) -> bool {
        let sent = self.jobs.as_ref().is_some_and(|jobs| {
            jobs.send(Job::Refill(
                engine.opening(),
                engine.revision(),
                engine.project_arc().clone(),
                target,
            ))
            .is_ok()
        });
        if sent {
            self.refilling = Some(engine.opening());
        } else {
            self.jobs = None;
        }
        sent
    }

    /// Store finished stale results and queue the current revision; hand
    /// back a finished explicit refill and any errors observed without
    /// discarding stored or refilled state.
    pub fn poll(&mut self, engine: &mut Engine) -> Polled {
        let mut polled = Polled::default();
        let mut retry = None;
        // A refill asked for in another project ends with it.
        let opening = engine.opening();
        self.refilling = self.refilling.filter(|o| *o == opening);
        if let Some(results) = &self.results {
            loop {
                match results.try_recv() {
                    Ok(Done::Stale(of, ..)) if of != opening => {}
                    Ok(Done::Stale(_, revision, Ok(copper))) => {
                        if revision == engine.revision() && !copper.is_empty() {
                            match engine.store_fills(revision, copper) {
                                Ok(count) => polled.stored += count,
                                Err(error) => polled.errors.push(error.to_string()),
                            }
                        }
                    }
                    Ok(Done::Stale(_, revision, Err(error))) => {
                        let key = (opening, revision);
                        if self.reported != Some(key) && revision == engine.revision() {
                            self.reported = Some(key);
                            polled
                                .errors
                                .push(format!("Fills could not be computed: {error}"));
                        }
                    }
                    Ok(Done::Refill(of, ..)) if of != opening => {}
                    Ok(Done::Refill(_, revision, target, computed)) => {
                        self.refilling = None;
                        match computed {
                            Ok(copper) if engine.still_at(revision) => {
                                polled.refilled = Some(copper);
                            }
                            // The board moved on while it ran: again.
                            Ok(_) => retry = Some(target),
                            Err(error) => {
                                polled
                                    .errors
                                    .push(format!("The fills could not be refilled: {error}"));
                            }
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.results = None;
                        break;
                    }
                }
            }
        }
        if let Some(target) = retry {
            self.refill(engine, target);
        }
        let revision = engine.revision();
        let key = (opening, revision);
        if self.sent != Some(key) {
            self.sent = Some(key);
            if !engine.project().fills.is_empty()
                && let Some(jobs) = &self.jobs
                && jobs
                    .send(Job::Stale(opening, revision, engine.project_arc().clone()))
                    .is_err()
            {
                self.jobs = None;
            }
        }
        polled
    }
}

/// A worker that computes nothing by itself, and the results a test hands it:
/// copper is stored exactly when the test says.
#[cfg(test)]
pub struct Held(Sender<Done>);

#[cfg(test)]
impl Held {
    /// The stale fills' copper of `engine`'s revision is ready: the next
    /// [`FillWorker::poll`] stores it. Returns how many fills it has.
    pub fn release(&self, engine: &Engine) -> Result<usize, String> {
        let copper = compute_stale(engine.project(), &mut FillCache::default())
            .map_err(|e| e.to_string())?;
        let count = copper.len();
        self.0
            .send(Done::Stale(engine.opening(), engine.revision(), Ok(copper)))
            .map_err(|e| e.to_string())?;
        Ok(count)
    }
}

#[cfg(test)]
impl FillWorker {
    /// A worker whose results [`Held`] hands over.
    pub fn held() -> (Self, Held) {
        let (outbox, results) = mpsc::channel();
        let worker = Self {
            jobs: None,
            results: Some(results),
            sent: None,
            reported: None,
            refilling: None,
        };
        (worker, Held(outbox))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
    use sparksmith_core::library::{Outline, Segment};
    use sparksmith_core::model::CopperLayer;
    use sparksmith_core::model::fill::FillSpec;
    use sparksmith_core::{Operation, Outcome};

    #[test]
    fn stale_fills_are_refilled_in_the_background_without_an_undo_step()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::showcase()?;
        let gnd = engine
            .project()
            .nets
            .iter()
            .find(|n| n.name == "GND")
            .map(|n| n.id)
            .ok_or("gnd")?;
        let outline = Outline {
            start: sparksmith_core::units::PointNm::ORIGIN,
            segments: vec![
                Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([44.0, 0.0])?,
                },
                Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([44.0, 28.0])?,
                },
                Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([0.0, 28.0])?,
                },
                Segment::Line {
                    to: sparksmith_core::units::PointNm::ORIGIN,
                },
            ],
        };
        let Outcome::FillAdded { fill } = engine.apply(
            engine.revision(),
            Operation::Fill(FillCommand::Add {
                fill: Box::new(FillSpec {
                    region: sparksmith_core::model::fill::FillRegion::Drawn,
                    name: "GND".into(),
                    net: Some(gnd),
                    layer: CopperLayer::Bottom,
                    outline,
                    priority: 0,
                    settings: Default::default(),
                }),
            }),
        )?
        else {
            return Err("no fill".into());
        };
        let mut worker = FillWorker::start(egui::Context::default());
        let added = engine.revision();
        let mut stored = 0;
        for _ in 0..600 {
            let polled = worker.poll(&mut engine);
            assert!(polled.errors.is_empty(), "{:?}", polled.errors);
            stored += polled.stored;
            if stored > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // The new pour, and the showcase's pour of the net under it: whose
        // islands stay is settled for the two together.
        let settled: Vec<_> = engine
            .project()
            .fills
            .iter()
            .filter(|f| f.net == Some(gnd) && f.layer == CopperLayer::Bottom)
            .map(|f| f.id)
            .collect();
        assert!(settled.len() == 2 && settled.contains(&fill), "{settled:?}");
        assert_eq!(stored, settled.len());
        assert_eq!(engine.revision(), added + 1);
        let computed = engine
            .project()
            .fill(fill)
            .and_then(|f| f.computed.clone())
            .ok_or("not stored")?;
        // The same copper `fill.refill` stores.
        // The showcase has pours of its own, so the added fill is looked
        // up by its id.
        let fresh = sparksmith_core::layout::fill::refill(engine.project(), RefillTarget::All)?;
        let direct = fresh
            .into_iter()
            .find(|(id, _)| *id == fill)
            .map(|(_, c)| c);
        assert_eq!(direct.as_ref(), Some(&computed));
        // Undo goes back over the fill add, not the refill.
        engine.undo()?;
        assert!(engine.project().fill(fill).is_none());
        Ok(())
    }

    /// R7-3: revisions that queue while the worker computes are not
    /// computed one by one: only the newest is, and the ones it replaced
    /// never answer.
    #[test]
    fn revisions_queued_behind_a_refill_are_skipped_but_the_newest()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::showcase()?;
        let mut worker = FillWorker::start(egui::Context::default());
        let jobs = worker.jobs.take().ok_or("no worker")?;
        let results = worker.results.take().ok_or("no worker")?;
        let opening = engine.opening();
        for revision in 1..=4u64 {
            let mut project = engine.project().clone();
            for track in &mut project.tracks {
                track.width_nm =
                    track
                        .width_nm
                        .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(
                            0.01 * revision as f64,
                        )?)?;
            }
            jobs.send(Job::Stale(opening, revision, Arc::new(project)))?;
        }
        let mut answered = Vec::new();
        while let Ok(done) = results.recv_timeout(std::time::Duration::from_secs(60)) {
            if let Done::Stale(done_opening, revision, computed) = done {
                assert_eq!(done_opening, opening);
                computed?;
                answered.push(revision);
                if revision == 4 {
                    break;
                }
            }
        }
        // Revisions queued behind an active refill are skipped; at most one
        // earlier revision may have started before the rest arrived, and the
        // newest revision (4) always answers last.
        assert!(
            !answered.is_empty()
                && answered.len() <= 2
                && answered.last() == Some(&4)
                && answered.windows(2).all(|w| w[0] < w[1]),
            "{answered:?}"
        );
        Ok(())
    }

    /// A refill asked for in one project never runs on the next one: it is
    /// dropped, not computed again for the document opened meanwhile.
    #[test]
    fn a_refill_ends_with_the_project_it_was_asked_in() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::showcase()?;
        let mut worker = FillWorker::start(egui::Context::default());
        assert!(worker.refill(&engine, RefillTarget::All));
        engine.replace_document(Engine::showcase()?.to_file())?;
        for _ in 0..400 {
            let polled = worker.poll(&mut engine);
            assert!(polled.errors.is_empty(), "{:?}", polled.errors);
            assert!(polled.refilled.is_none());
            assert!(!worker.refilling());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    /// An explicit refill runs on the worker: the UI thread gets the
    /// copper back and commits it as one undoable `fill.store_all`, the
    /// same copper `fill.refill` stores.
    #[test]
    fn an_explicit_refill_comes_back_for_one_undo_step() -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::layout::fill::StoredFill;
        let mut engine = Engine::showcase()?;
        let mut worker = FillWorker::start(egui::Context::default());
        // Let the background pass settle first.
        for _ in 0..100 {
            let polled = worker.poll(&mut engine);
            assert!(polled.errors.is_empty(), "{:?}", polled.errors);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let before = engine.revision();
        assert!(worker.refill(&engine, RefillTarget::All));
        assert!(worker.refilling());
        let mut refilled = None;
        for _ in 0..600 {
            let polled = worker.poll(&mut engine);
            assert!(polled.errors.is_empty(), "{:?}", polled.errors);
            if let Some(copper) = polled.refilled {
                refilled = Some(copper);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let copper = refilled.ok_or("no refill")?;
        assert!(!worker.refilling());
        assert_eq!(engine.revision(), before, "nothing stored by the worker");
        let direct = refill(engine.project(), RefillTarget::All)?;
        assert_eq!(copper, direct);
        engine.apply(
            engine.revision(),
            Operation::Fill(FillCommand::StoreAll {
                fills: copper
                    .into_iter()
                    .map(|(fill, copper)| StoredFill { fill, copper })
                    .collect(),
            }),
        )?;
        assert!(engine.can_undo());
        Ok(())
    }

    #[test]
    fn poll_preserves_stored_and_refilled_state_alongside_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::showcase()?;
        let (mut worker, held) = FillWorker::held();
        let revision = engine.revision();
        let copper = refill(engine.project(), RefillTarget::All)?;
        assert!(!copper.is_empty());
        held.0
            .send(Done::Stale(engine.opening(), revision, Ok(copper.clone())))?;
        held.0.send(Done::Refill(
            engine.opening(),
            revision + 1,
            RefillTarget::All,
            Err("simulated refill error".into()),
        ))?;
        let polled = worker.poll(&mut engine);
        assert_eq!(polled.stored, copper.len());
        assert_eq!(polled.errors.len(), 1, "{:?}", polled.errors);
        assert!(polled.errors[0].contains("simulated refill error"));
        Ok(())
    }

    /// D8: switching from a fill-free board A to a stale-fill board B at the
    /// exact same local revision (distinct opening) must queue & store B's
    /// fills and ignore any late stale result or error from board A without
    /// poisoning B's error reporting.
    #[test]
    fn switching_between_equal_revision_boards_queues_fills_and_ignores_late_stale_results()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut board_a = Engine::from_file(Engine::default().to_file())?;
        assert!(board_a.project().fills.is_empty());

        let mut stale_file = Engine::showcase()?.to_file();
        for fill in &mut stale_file.project.fills {
            fill.computed = None;
        }
        let mut board_b = Engine::from_file(stale_file.clone())?;
        assert!(!board_b.project().fills.is_empty());
        let shared_rev = board_a.revision();
        assert_eq!(board_b.revision(), shared_rev);
        assert_ne!(board_a.opening(), board_b.opening());
        assert!(
            board_b.project().fills.iter().all(|f| f.computed.is_none()),
            "freshly opened board B should start with stale fills"
        );

        // 1. Poll fill-free board A, then switch to stale-fill board B at the same revision.
        let mut worker = FillWorker::start(egui::Context::default());
        let polled_a = worker.poll(&mut board_a);
        assert_eq!(polled_a.stored, 0);
        assert!(polled_a.errors.is_empty(), "{:?}", polled_a.errors);

        let mut stored_b = 0;
        for _ in 0..600 {
            let polled_b = worker.poll(&mut board_b);
            assert!(polled_b.errors.is_empty(), "{:?}", polled_b.errors);
            stored_b += polled_b.stored;
            if stored_b > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            stored_b > 0,
            "board B at matching revision must automatically queue and store its stale fills"
        );
        assert!(
            board_b.project().fills.iter().all(|f| f.computed.is_some()),
            "all fills on board B should now be computed"
        );

        // 2. Late Done::Stale from board A (both Ok and Err) at matching revision
        //    must be ignored on board B and must not poison B's error reporting.
        let mut board_b2 = Engine::from_file(stale_file)?;
        assert_eq!(board_b2.revision(), shared_rev);
        let opening_a = board_a.opening();
        let opening_b2 = board_b2.opening();
        assert_ne!(opening_a, opening_b2);
        let copper_b2 = refill(board_b2.project(), RefillTarget::All)?;
        assert!(!copper_b2.is_empty());

        let (mut held_worker, held) = FillWorker::held();
        let _ = held_worker.poll(&mut board_a);
        held.0
            .send(Done::Stale(opening_a, shared_rev, Ok(copper_b2.clone())))?;
        held.0.send(Done::Stale(
            opening_a,
            shared_rev,
            Err("late board A failure".into()),
        ))?;
        let polled_late = held_worker.poll(&mut board_b2);
        assert_eq!(polled_late.stored, 0, "late board A fill must be ignored");
        assert!(
            polled_late.errors.is_empty(),
            "late board A error must be ignored: {:?}",
            polled_late.errors
        );
        assert_eq!(board_b2.revision(), shared_rev);

        // Board B's own error at shared_rev must still be reported once (not poisoned by A).
        held.0.send(Done::Stale(
            opening_b2,
            shared_rev,
            Err("board B failure".into()),
        ))?;
        held.0.send(Done::Stale(
            opening_b2,
            shared_rev,
            Err("board B failure".into()),
        ))?;
        let polled_err = held_worker.poll(&mut board_b2);
        assert_eq!(polled_err.errors.len(), 1, "{:?}", polled_err.errors);
        assert!(polled_err.errors[0].contains("board B failure"));
        Ok(())
    }
}
