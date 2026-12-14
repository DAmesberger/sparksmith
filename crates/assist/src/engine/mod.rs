//! The decision engine's host loop (`docs/decision-engine.md`, slice E1).
//!
//! A plugin is one pure function, `step(state, event) -> (state,
//! requests)`, in a WebAssembly module ([`Stepper`]). This module drives
//! it: [`Run`] holds what the host keeps for a run (the plugin's state,
//! what is open, the ledger, the content behind handles, the record) and
//! holds every step to the wire's rules; [`start`] and [`resume`] carry
//! the plugin's requests out through a [`Host`] and deliver the answers,
//! until the plugin ends the run. [`replay`] runs a record again with no
//! model and no entry.
//!
//! The plugin has no rights of its own: a call is one call through the
//! front door as the run's caller, and what a run may reach is decided by
//! the app's grants and gates, in the [`Host`].
pub mod bench;
mod bundle;
mod drive;
pub mod external;
pub mod faults;
pub mod held;
mod host;
pub mod inspect;
pub mod measure;
mod run;
mod store;
mod view;

#[cfg(test)]
mod external_tests;
#[cfg(test)]
mod lab_tests;
#[cfg(test)]
mod tests;

pub use bundle::{Bundle, Chosen, Harness, How};
pub use drive::{
    Called, Condensing, End, Host, ModelAnswered, ModelAsk, RefusedCall, Shown, Start, Turn,
    WINDOW_BUSY, Waited, WindowWait, resume, start,
};
pub use external::{
    DRIVER_FILE, ExternalDriver, ExternalStart, IMAGES_DIR, LedgerCounts, SavedRunInfo,
    SessionWorkflowDriver, StepOutcome, SubmitAnswer, load_installed_bundle,
};
pub use host::{
    CHILD_IDS, CHILDREN_FOLDER, MAX_CHILDREN, Person, PluginOutcome, PluginRun, RECORD_FILE,
    RUN_FILE, resume_plugin, run_plugin,
};
pub use run::{Ended, Open, Run, StepRow, Stepped, Stepper, replay};
pub use store::{Blobs, LEDGER, Ledger};
pub use view::{canonical, text, view};
