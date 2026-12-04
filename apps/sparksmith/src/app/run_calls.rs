//! A plugin run's `library.generate_part` is made ready off the window's
//! thread. Running the module and building the part's model held a frame
//! for about 1.7 s; now a worker does that on a fork of the engine
//! (`Session::prepare_generate`, the request split `generators::command`
//! uses) while the window keeps drawing and the run's step reads running.
//! The call itself then runs on the window's thread as before, through the
//! same gate, so a question it asks is asked on the frame; it finds its
//! request ready and only applies it, as one edit at the revision it was
//! made at. A document that moved meanwhile is prepared again on a new
//! fork, a few times at most, and then the call runs on the frame as it
//! did before. Entries that own session state (KiCad reads and builds, the
//! working pinout documents) and every other entry stay on the window's
//! thread: measured, they are under budget.
use crate::assistant::worker::ToolRequest;
use sparksmith_automation::Session;
use sparksmith_automation::session::generators::{GeneratePartParams, Prepared};
use sparksmith_core::Engine;
use std::sync::mpsc::{Receiver, TryRecvError};

/// The entry made ready off the window's thread.
pub(super) const ROUTED: &str = "library.generate_part";
/// How many times a request is prepared again because the document moved
/// while it was being made, before it runs on the frame.
pub(super) const MAX_ATTEMPTS: u32 = 3;

/// A call of a run whose request is being made ready.
pub(super) struct Preparing {
    pub request: ToolRequest,
    pub allowed: bool,
    pub attempts: u32,
    receiver: Receiver<Result<Prepared, String>>,
}

impl Preparing {
    /// The worker's answer, once it has one: the prepared request, or why
    /// it could not be made (the call then makes it, and says so itself).
    pub fn poll(&mut self) -> Option<Result<Prepared, String>> {
        match self.receiver.try_recv() {
            Ok(done) => Some(done),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("the worker ended".into())),
        }
    }
}

/// Whether `request` is a run's call this module makes ready.
pub(super) fn routed(request: &ToolRequest) -> bool {
    request
        .run
        .as_ref()
        .is_some_and(|run| run.entry && !run.dry_run)
        && request.verb == ROUTED
}

/// Make `request` ready on a fork of `engine`, on a thread of its own;
/// the request back when it cannot be (its parameters do not read, or no
/// thread starts), to run on the frame as before.
pub(super) fn start(
    ctx: &egui::Context,
    engine: &Engine,
    request: ToolRequest,
    allowed: bool,
    attempts: u32,
    #[cfg(test)] hold: Option<std::sync::Arc<Hold>>,
) -> Result<Preparing, Box<ToolRequest>> {
    // The front door gives an edit the revision it is made at; so does this.
    let mut input = request.input.clone();
    if let Some(object) = input.as_object_mut() {
        object
            .entry("expected_revision")
            .or_insert_with(|| engine.revision().into());
    }
    let Ok(params) = serde_json::from_value::<GeneratePartParams>(input) else {
        return Err(Box::new(request));
    };
    let mut fork = engine.fork();
    let (sender, receiver) = std::sync::mpsc::channel();
    let repaint = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("sparksmith-prepare-part".into())
        .spawn(sparksmith_core::library::standards::carried(move || {
            #[cfg(test)]
            if let Some(hold) = hold {
                hold.wait();
            }
            let mut session = Session::lending();
            let done = session
                .lend(&mut fork, None, |s| s.prepare_generate(&params))
                .map_err(|e| e.to_string());
            let _ = sender.send(done);
            repaint.request_repaint();
        }));
    if spawned.is_err() {
        return Err(Box::new(request));
    }
    Ok(Preparing {
        request,
        allowed,
        attempts,
        receiver,
    })
}

/// A test's hold on the worker: each preparation counts itself, then
/// waits until the test releases it (at most 30 s), so a test can see the
/// window drawing while the call is out.
#[cfg(test)]
pub(crate) struct Hold {
    gate: std::sync::Mutex<Receiver<()>>,
    pub started: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl Hold {
    /// A hold, and the sender that releases one preparation per message.
    pub(crate) fn new() -> (std::sync::Arc<Self>, std::sync::mpsc::Sender<()>) {
        let (release, gate) = std::sync::mpsc::channel();
        (
            std::sync::Arc::new(Self {
                gate: std::sync::Mutex::new(gate),
                started: std::sync::atomic::AtomicUsize::new(0),
            }),
            release,
        )
    }

    fn wait(&self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(gate) = self.gate.lock() {
            let _ = gate.recv_timeout(std::time::Duration::from_secs(30));
        }
    }
}
