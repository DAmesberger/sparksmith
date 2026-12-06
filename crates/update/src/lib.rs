//! The update check and the in-place update (docs: the help topic
//! `guide/updates`; design: `docs/releasing.md`).
//!
//! The check lists the project's GitHub releases in one anonymous request and
//! offers the newest one this build may take ([`release::offered`]): a
//! pre-release build takes the newest newer release of either kind, a stable
//! build only stable releases. Nothing about the person or their designs is
//! sent; the comparison happens here.
//!
//! An update downloads the package that fits this installation, verifies it
//! against the release's `SHA256SUMS.txt` (and its minisign signature once the
//! project signs its releases, [`verify::PUBLIC_KEY`]), unpacks it beside the
//! installation and swaps it in by renames, so the running program keeps its
//! files and a failure leaves the installation as it was ([`install`]).
//!
//! The version comparison, the release parser, the check schedule, the
//! checksum and signature checks and the swap with rollback are adapted from
//! Solidcraft's updater (`crates/ui-egui/src/update.rs` and
//! `update/install.rs` at revision `f504c82216`, MIT option; ATTRIBUTION.md).
//! The installation shapes, the folder swap and the channel rule are
//! Sparksmith's own.
//!
//! The network comes in as two functions ([`net::Get`], [`net::Download`]), so
//! everything here runs in tests on files; [`net::github`] makes the real ones.

pub mod install;
pub mod journal;
pub mod lock;
pub mod memo;
pub mod net;
pub mod release;
pub mod unpack;
pub mod verify;

/// The repository whose releases are checked: public, so an anonymous
/// request sees them.
pub const REPO: &str = "DAmesberger/sparksmith";
/// The one request of a check: the newest releases, pre-releases included.
pub const RELEASES_API: &str =
    "https://api.github.com/repos/DAmesberger/sparksmith/releases?per_page=30";
/// The releases page, for Download when a release has no fitting package.
pub const RELEASES_PAGE: &str = "https://github.com/DAmesberger/sparksmith/releases";
/// Every link an update follows starts here: assets of this repository's
/// releases, never anything else the answer names.
pub const DOWNLOAD_PREFIX: &str = "https://github.com/DAmesberger/sparksmith/releases/download/";
/// The User-Agent of every request: the same for everyone, naming no
/// version, machine or person.
pub const USER_AGENT: &str = "Sparksmith-update-check";

/// Turns every check off when set to `0` (managed machines).
pub const CHECK_ENV: &str = "SPARKSMITH_UPDATE_CHECK";
/// A folder standing in for GitHub: `releases.json` (the answer) and the
/// release's files, by name ([`net::files`]; tests, screenshots).
pub const FEED_ENV: &str = "SPARKSMITH_UPDATE_FEED";

/// This build's version, as its releases are tagged without the `v`.
pub fn current_version() -> &'static str {
    sparksmith_core::product::VERSION
}

/// The release workflow made this build (`cargo xtask package --release`
/// sets `SPARKSMITH_RELEASE`): only such builds check. A build from a
/// checkout, or a package made locally, never does.
pub fn release_build() -> bool {
    option_env!("SPARKSMITH_RELEASE").is_some_and(|v| v == "1") && !cfg!(debug_assertions)
}

/// [`FEED_ENV`] is honoured: never in a package the release workflow made
/// (`SPARKSMITH_RELEASE`), so a variable in the environment can't stand in
/// for GitHub, whose answers are checked against the project's links; in
/// tests and builds for the desktop's end-to-end runs it is.
pub fn feed_allowed() -> bool {
    option_env!("SPARKSMITH_RELEASE") != Some("1")
}
