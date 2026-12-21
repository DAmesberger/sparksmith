//! Live MCP: AI assistants edit the project open in the desktop window, on
//! the window's own engine and undo history.
//!
//! The window hands each call its [`WindowHost`], so the `view` entries
//! (selection, workspace, sheet, 2D or 3D) run in it and the busy rule is
//! the front door's ([`front::busy`]).
//!
//! The channel is Solidcraft's control channel (`solidcraft-control`,
//! docs/control-protocol.md there): a loopback-only listener, a per-session
//! token kept in a file only the user can read, one JSON line per request
//! and per reply. Each connection's thread hands its requests to the window
//! ([`Endpoint::next`]), which answers them on the UI thread between frames
//! with [`admit`] and [`run`]: the front door ([`Surface::call`]) the
//! headless transports use, over the window's engine ([`Session::lend`]).
//!
//! Two methods are served: [`CALL`] (one [`Call`] envelope: `entry`,
//! `params`, `expected_revision`, `dry_run`) and [`REVISION`]. A call that
//! changes the project names the revision it was prepared against, which
//! the front door checks as for every transport. Any call but a read or a
//! dry run is refused while the person is typing, dragging or has a menu,
//! dialog or review open. The permission gate decides as for any remote
//! agent, under the window's [`grant`]; Ask waits for the person's Allow in
//! the window. The CLI's `mcp --live` bridges an MCP client to this channel
//! ([`Client`]).
use crate::front::{self, AlreadyAllowed, Asker, Call, CallCx, NoOne, Surface, WindowHost};
use crate::gate::{Decision, Grant, Mode, Principal, Question, failure};
use crate::session::Session;
use serde_json::{Value, json};
use solidcraft_control::Effect;
use solidcraft_control::auth;
pub use solidcraft_control::auth::{App, ClientToken, Listen};
use solidcraft_control::server::{Hub, Protocol, Summary, Waits};
pub use solidcraft_control::{
    ControlRequest, DOCUMENT_WATCH, DocumentWatch, FeatureChanges, FeatureRef, KeptFeature,
    Subscriber,
};
use sparksmith_core::Class;
use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Run one call of the front door: a [`Call`] envelope.
pub const CALL: &str = "surface.call";
/// The project's revision now, and whether it can undo and redo.
pub const REVISION: &str = "project.revision";
/// Subscribe to live document change notifications (`control.subscribe`).
pub const SUBSCRIBE: &str = "control.subscribe";
/// The first port tried; the next free one of [`auth::PORT_TRIES`] when it
/// is taken. Below the ephemeral ranges, apart from Solidcraft's 27878.
pub const DEFAULT_PORT: u16 = 27979;
/// SolidCraft's default loopback control port (Slice B7 live IPC).
pub const SOLIDCRAFT_DEFAULT_PORT: u16 = 27878;
/// SolidCraft's change event name on its loopback control channel.
pub const SOLIDCRAFT_CHANGE_EVENT: &str = "design.changed";
/// How a remote agent on the live channel is named to the gate.
const CLIENT: &str = "live";
/// Connections served at once.
const MAX_CONNECTIONS: usize = 8;
/// The longest request line, as the MCP server's.
const MAX_LINE: usize = crate::mcp::MAX_LINE;
/// The longest reply a bridge reads (a `verbose` snapshot of a large board).
const MAX_REPLY: usize = 256 * 1024 * 1024;
/// How long a request waits for the window and for the person's answer: as
/// long as its client does. Its closed connection ends it
/// ([`Protocol::stop_on_disconnect`]).
const WAIT: Duration = Duration::MAX;
/// How long a new connection has to show the token: an unauthenticated
/// program must not keep one of the [`MAX_CONNECTIONS`].
const TOKEN_WAIT: Duration = Duration::from_secs(5);
const ACCEPT_POLL: Duration = Duration::from_millis(25);
/// Where a refused client reads how to connect.
const DOCS: &str = concat!(
    "the ",
    sparksmith_core::product_name!(),
    " README, section Live MCP"
);

/// Sparksmith's control channel: token files in `<config>/control`
/// (`SPARKSMITH_CONFIG_DIR` moves the config folder, `SPARKSMITH_CONTROL_DIR`
/// the token folder) and `SPARKSMITH_CONTROL_TOKEN` for a harness.
pub const APP: App = App {
    name: sparksmith_core::product::NAME,
    data_dir: config_dir,
    env: control_env,
    utc: seconds,
    default_port: DEFAULT_PORT,
};

fn config_dir() -> Option<PathBuf> {
    sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| dirs.config)
}

fn control_env(name: &str) -> Option<OsString> {
    std::env::var_os(format!("SPARKSMITH_{name}"))
}

/// SolidCraft's control channel descriptor for Slice B7 discovery
/// (`SOLIDCRAFT_CONTROL_DIR`, `SOLIDCRAFT_CONTROL_TOKEN`, default port 27878).
pub const SOLIDCRAFT_APP: App = App {
    name: "SolidCraft",
    data_dir: solidcraft_data_dir,
    env: solidcraft_control_env,
    utc: seconds,
    default_port: SOLIDCRAFT_DEFAULT_PORT,
};

fn solidcraft_data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("SOLIDCRAFT_DATA_DIR")
        .or_else(|| std::env::var_os("SOLIDCRAFT_CONFIG_DIR"))
    {
        return Some(PathBuf::from(dir));
    }
    config_dir().and_then(|dir| dir.parent().map(|parent| parent.join("solidcraft")))
}

fn solidcraft_control_env(name: &str) -> Option<OsString> {
    std::env::var_os(format!("SOLIDCRAFT_{name}"))
}

fn seconds(secs: u64) -> String {
    format!("at {secs} s after the Unix epoch")
}

/// Stable document identifier reported by [`SUBSCRIBE`], [`REVISION`], and
/// [`Endpoint::publish_live`], bound to the active board identity and
/// [`sparksmith_core::Engine::opening`] so switching between boards at the same
/// local revision produces distinct identifiers.
pub fn document_id(session: &Session) -> String {
    let base = if let Some(path) = session.path() {
        path.display().to_string()
    } else {
        let name = session.engine().project().name.trim();
        if !name.is_empty() {
            format!("project:{name}")
        } else {
            "untitled".to_owned()
        }
    };
    let opening = session.engine().opening();
    match session.board_id() {
        Some(board) if !board.is_empty() => format!("{base}#{board}@{opening}"),
        _ => format!("{base}@{opening}"),
    }
}

/// Extract an optional `expected_document_id` / `document_id` field from a
/// `surface.call` parameter object before deserializing [`Call`] (which denies
/// unknown fields).
fn strip_expected_document_id(params: &Value) -> (Option<String>, Value) {
    let Some(obj) = params.as_object() else {
        return (None, params.clone());
    };
    if !obj.contains_key("expected_document_id") && !obj.contains_key("document_id") {
        return (None, params.clone());
    }
    let expected = obj
        .get("expected_document_id")
        .or_else(|| obj.get("document_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut cleaned = obj.clone();
    cleaned.remove("expected_document_id");
    cleaned.remove("document_id");
    (expected, Value::Object(cleaned))
}

/// What the live channel's requests are, for the control server's
/// messages and waits.
struct LiveProtocol;

impl Protocol for LiveProtocol {
    fn summary(&self, method: &str, params: &Value) -> Summary {
        // What the call does is its effective class, as the gate decides
        // it: `project.apply_all` of `library.publish` is Ask, a read
        // naming a path is too. An unreadable one is refused at once.
        let typed = (method == CALL)
            .then(|| {
                let (_, cleaned) = strip_expected_document_id(params);
                serde_json::from_value::<Call>(cleaned).ok()
            })
            .flatten()
            .and_then(|call| front::read(&call).ok())
            .map(|target| target.request);
        let class = typed.as_ref().map(crate::Request::effective_class);
        let names_path = typed.as_ref().is_some_and(|typed| !typed.names_no_path());
        let entry = params
            .get("entry")
            .and_then(Value::as_str)
            .and_then(crate::session::metadata::find)
            .map(|meta| meta.name.as_str());
        let effect = match (method, class) {
            // A show entry changes only the window, never the project.
            (REVISION | SUBSCRIBE, _) | (_, Some(Class::Read | Class::Show)) => Effect::ReadsOnly,
            (_, Some(Class::Ask)) if names_path => Effect::WritesFile,
            _ => Effect::Changes,
        };
        Summary {
            what: match entry {
                Some(entry) => format!("`{method}` ({entry})"),
                None => format!("`{}`", method.chars().take(64).collect::<String>()),
            },
            effect,
            command: entry,
            steps: None,
            long: false,
        }
    }
    /// A request is its client's: one that closed the connection (its call
    /// was cancelled, or it ended) is never run or held any more.
    fn stop_on_disconnect(&self, _method: &str) -> bool {
        true
    }
    fn document(&self) -> &'static str {
        "project"
    }
    fn change_event(&self) -> &'static str {
        "project.changed"
    }
    fn revision_method(&self) -> &'static str {
        REVISION
    }
    fn docs(&self) -> &'static str {
        DOCS
    }
    fn capabilities(&self) -> Value {
        json!({
            "methods": [CALL, REVISION, SUBSCRIBE],
            "subscribe": {"changes": true, "in_progress": true},
        })
    }
    fn is_read_only(&self, method: &str, params: &Value) -> bool {
        matches!(method, REVISION | SUBSCRIBE)
            || (method == CALL && {
                let (_, cleaned) = strip_expected_document_id(params);
                serde_json::from_value::<Call>(cleaned)
                    .ok()
                    .and_then(|call| front::read(&call).ok())
                    .is_some_and(|target| {
                        matches!(target.request.effective_class(), Class::Read | Class::Show)
                    })
            })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The open connections, kept so turning the channel off closes them.
#[derive(Default)]
struct Open {
    next: u64,
    streams: Vec<(u64, TcpStream)>,
}

/// The window's end of the live channel, from turning it on until it is
/// dropped: the listener, the token and its files, and the requests the
/// connections hand over. Dropping it stops listening, closes every
/// connection and removes the token and discovery files.
pub struct Endpoint {
    port: u16,
    token: String,
    app: App,
    watch: &'static DocumentWatch,
    requests: Receiver<ControlRequest>,
    stop: Arc<AtomicBool>,
    open: Arc<Mutex<Open>>,
    worker: std::thread::Thread,
    token_file: Option<PathBuf>,
    discovery: bool,
}

impl std::fmt::Debug for Endpoint {
    /// Never the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    /// Listen on loopback as `listen` says, with a new token (or the app's
    /// `CONTROL_TOKEN`), written to `app`'s token file for the port, which
    /// also becomes the discovery file's port. `wake` makes the window look
    /// at its requests now.
    pub fn start(
        app: App,
        listen: Listen,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::start_with_watch(app, listen, &DOCUMENT_WATCH, wake)
    }

    /// [`Endpoint::start`] backed by a specific [`DocumentWatch`] (useful for
    /// isolated integration tests alongside the process-wide [`DOCUMENT_WATCH`]).
    pub fn start_with_watch(
        app: App,
        listen: Listen,
        watch: &'static DocumentWatch,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let listener = match listen {
            Listen::Exact(port) => TcpListener::bind(("127.0.0.1", port))?,
            Listen::Default => auth::bind_with_fallback(app.default_port, auth::PORT_TRIES)?,
        };
        let port = listener.local_addr()?.port();
        let token = app
            .env_token()
            .or_else(solidcraft_control::server::new_token)
            .ok_or_else(|| std::io::Error::other("the system gave no random token"))?;
        let token_file = app.token_path(port);
        if let Some(path) = &token_file {
            app.write_token_file(path, &token)?;
        }
        let discovery = token_file.is_some() && app.write_current_port(port).is_ok();
        listener.set_nonblocking(true)?;
        let (send, requests) = mpsc::channel();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let hub_wake = Arc::clone(&wake);
        let hub = Arc::new(
            Hub::new(LiveProtocol, move || hub_wake(), MAX_LINE)
                .with_watch(watch)
                .with_waits(Waits {
                    short: WAIT,
                    long: WAIT,
                    token: TOKEN_WAIT,
                }),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let open = Arc::new(Mutex::new(Open::default()));
        let (worker_stop, worker_open, worker_token) = (
            Arc::clone(&stop),
            Arc::clone(&open),
            Arc::new(token.clone()),
        );
        let worker = std::thread::Builder::new()
            .name("sparksmith-live-mcp".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(_) => {
                            std::thread::park_timeout(ACCEPT_POLL);
                            continue;
                        }
                    };
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let id = {
                        let mut open = lock(&worker_open);
                        if open.streams.len() >= MAX_CONNECTIONS {
                            drop(open);
                            let mut refused = stream;
                            let _ = refused
                                .write_all(b"{\"ok\":false,\"error\":\"too many connections\"}\n");
                            continue;
                        }
                        let Ok(clone) = stream.try_clone() else {
                            continue;
                        };
                        open.next = open.next.wrapping_add(1);
                        let id = open.next;
                        open.streams.push((id, clone));
                        id
                    };
                    wake();
                    let (hub, send, token, open, wake) = (
                        Arc::clone(&hub),
                        send.clone(),
                        Arc::clone(&worker_token),
                        Arc::clone(&worker_open),
                        Arc::clone(&wake),
                    );
                    let served = std::thread::Builder::new()
                        .name("sparksmith-live-peer".into())
                        .spawn(move || {
                            hub.serve(stream, &token, send, false);
                            lock(&open).streams.retain(|(i, _)| *i != id);
                            wake();
                        });
                    if served.is_err() {
                        lock(&worker_open).streams.retain(|(i, _)| *i != id);
                    }
                }
                for (_, stream) in lock(&worker_open).streams.drain(..) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            })?;
        Ok(Self {
            port,
            token,
            app,
            watch,
            requests,
            stop,
            open,
            worker: worker.thread().clone(),
            token_file,
            discovery,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// This session's token, for a client the host configures itself and
    /// for tests. Never log it.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The [`DocumentWatch`] subscribed peers listen to on this endpoint.
    pub fn watch(&self) -> &'static DocumentWatch {
        self.watch
    }

    /// Whether at least one peer has an active `control.subscribe` stream.
    pub fn subscribed(&self) -> bool {
        self.watch.subscribed()
    }

    /// Whether a subscriber requested feature-level diffs and the watch does
    /// not yet hold features for `(document_id, revision)`.
    pub fn wants_features(&self, document_id: &str, revision: u64) -> bool {
        self.watch.wants_features(document_id, revision)
    }

    /// Publish the current document state to subscribed peers via
    /// [`DocumentWatch::publish_live`], including whether an interactive edit
    /// (`in_progress`) is open.
    pub fn publish_live(&self, document_id: &str, revision: u64, in_progress: bool) {
        self.watch.publish_live(document_id, revision, in_progress);
    }

    /// Publish the current document state along with feature fingerprints so
    /// `control.subscribe {"changes": true}` subscribers receive typed feature
    /// diffs (`created`, `changed`, `deleted`).
    pub fn publish_features_live(
        &self,
        document_id: &str,
        revision: u64,
        features: Vec<KeptFeature>,
        in_progress: bool,
    ) {
        self.watch
            .publish_features_live(document_id, revision, features, in_progress);
    }

    /// Post a one-off structured event (`{"event": event, "params": params}`)
    /// to subscribed peers.
    pub fn post_event(&self, event: &str, params: Value) {
        self.watch.post(event, params);
    }

    /// Connections open now (one that has not shown the token yet closes
    /// within [`TOKEN_WAIT`]).
    pub fn connections(&self) -> usize {
        lock(&self.open).streams.len()
    }

    /// The next request a connection handed over, if any.
    pub fn next(&self) -> Option<ControlRequest> {
        self.requests.try_recv().ok()
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.worker.unpark();
        for (_, stream) in lock(&self.open).streams.drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(path) = &self.token_file {
            auth::remove_token_file(path, &self.token);
        }
        if self.discovery {
            self.app.remove_current_port(self.port, &self.token);
        }
    }
}

/// An MCP client's configuration for the CLI at `cli`: it finds the window
/// through the discovery file and reads the token from its file, so the
/// configuration holds no secret and outlives this session.
pub fn client_config(cli: &str) -> String {
    let config = json!({
        "mcpServers": {sparksmith_core::product::SHORT_NAME: {"command": cli, "args": ["mcp", "--live"]}}
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

/// What a remote agent may do in the window: `mode` and `folders` over
/// every module but `files`. Opening, saving and starting a project belong
/// to the window's own File workflow, which asks the person about unsaved
/// work and owns the file, so they are out of the agent's reach.
pub fn grant(mode: Mode, folders: impl IntoIterator<Item = std::path::PathBuf>) -> Grant {
    Grant::new(mode, folders).without_module("files")
}

/// The board and options behind a held native export. The window checks
/// this snapshot off-thread and presents the results before Allow.
#[derive(Debug)]
pub struct NativeExportReview {
    revision: u64,
    document: sparksmith_core::Document,
    checks: sparksmith_core::layout::CheckSettings,
    context: Option<Arc<sparksmith_core::library::standards::Context>>,
    params: crate::session::ExportNativeParams,
}

impl NativeExportReview {
    /// The document revision whose board will be exported.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The destination, resolved geometry tier and geometry-check override.
    pub fn params(&self) -> &crate::session::ExportNativeParams {
        &self.params
    }

    /// Production findings for the captured board and host check settings.
    pub fn preflight(
        &self,
    ) -> sparksmith_core::Result<sparksmith_core::fabrication::PreflightReport> {
        let _scope = self.context.as_ref().map(|context| context.enter());
        sparksmith_core::fabrication::preflight::report(
            &self.document.project,
            &self.document.drafts,
            None,
            &self.checks,
        )
    }

    fn matches(&self, engine: &sparksmith_core::Engine) -> bool {
        self.revision == engine.revision()
            && Arc::ptr_eq(&self.document.project, &engine.document().project)
            && Arc::ptr_eq(&self.document.drafts, &engine.document().drafts)
            && self.checks == *engine.check_settings()
            && match (&self.context, engine.context()) {
                (Some(reviewed), Some(current)) => Arc::ptr_eq(reviewed, current),
                (None, None) => true,
                _ => false,
            }
    }
}

/// How an admitted live MCP call interacts with the open document for Co-op
/// Room authorization and reconciler forwarding.
#[derive(Clone, Debug)]
pub enum CoopAction {
    /// Read-only, view-only, dry-run, or non-document-mutating export/query.
    ReadOnly,
    /// One or more core [`sparksmith_core::Operation`]s (`project.apply`,
    /// `project.apply_all`, `project.apply_update`, or any catalog operation entry).
    Operations {
        expected_revision: Option<u64>,
        operations: Vec<sparksmith_core::Operation>,
        batch: bool,
    },
    /// Undo one step (`project.undo`).
    Undo { expected_revision: u64 },
    /// Redo one step (`project.redo`).
    Redo { expected_revision: u64 },
    /// Document-mutating request that cannot be expressed as replicated Co-op operations.
    UnsupportedMutation,
}

/// Record the session's current [`document_id`] as observed (e.g. after a
/// live Co-op reconciler update advances `Engine::opening()` in place).
pub fn observe_document(session: &Session) {
    let id = document_id(session);
    session.observe_live_document(&id);
}

/// A call the window may run, with the grant it was admitted under.
#[derive(Clone, Debug)]
pub struct Admitted {
    call: Call,
    subject: &'static str,
    class: Class,
    policy: Grant,
    /// Engine opening this call was admitted against.
    opening: u64,
    /// Active board slug this call was admitted against, if any.
    board_id: Option<String>,
    /// Held for the person ([`Verdict::Ask`]): the host runs it only after
    /// their Allow.
    asked: bool,
    native_export: Option<Arc<NativeExportReview>>,
}

impl Admitted {
    /// The operation, query or request it names (`layout.add_via`).
    pub fn subject(&self) -> &'static str {
        self.subject
    }
    /// The snapshot to show when a person is asked to approve a native export.
    pub fn native_export(&self) -> Option<&Arc<NativeExportReview>> {
        self.native_export.as_ref()
    }
    pub fn class(&self) -> Class {
        self.class
    }
    /// Engine opening (`Engine::opening`) this call was admitted against.
    pub fn opening(&self) -> u64 {
        self.opening
    }
    /// Active board slug this call was admitted against, if any.
    pub fn board_id(&self) -> Option<&str> {
        self.board_id.as_deref()
    }
    /// Whether it is a dry run, which keeps nothing.
    pub fn dry_run(&self) -> bool {
        self.call.dry_run
    }
    /// Classify how this admitted call interacts with the open document so
    /// desktop hosts can enforce Co-op Room permissions and route mutations
    /// through the authoritative Co-op reconciler.
    pub fn coop_action(&self) -> CoopAction {
        if self.call.dry_run || matches!(self.class, Class::Read | Class::Show) {
            return CoopAction::ReadOnly;
        }
        let Ok(target) = front::read(&self.call) else {
            return CoopAction::UnsupportedMutation;
        };
        match target.request {
            crate::Request::Apply(params) => CoopAction::Operations {
                expected_revision: Some(params.expected_revision),
                operations: vec![params.operation],
                batch: false,
            },
            crate::Request::ApplyAll(params) => CoopAction::Operations {
                expected_revision: Some(params.expected_revision),
                operations: params.operations,
                batch: true,
            },
            crate::Request::ApplyUpdate(params) => CoopAction::Operations {
                expected_revision: Some(params.expected_revision),
                operations: vec![sparksmith_core::Operation::Update(Box::new(params))],
                batch: false,
            },
            crate::Request::Undo(params) => CoopAction::Undo {
                expected_revision: params.expected_revision,
            },
            crate::Request::Redo(params) => CoopAction::Redo {
                expected_revision: params.expected_revision,
            },
            crate::Request::New(_) | crate::Request::Open(_) => CoopAction::UnsupportedMutation,
            _ if target.expected.is_some() => CoopAction::UnsupportedMutation,
            _ => CoopAction::ReadOnly,
        }
    }
}

/// What the window does with one live request.
#[derive(Debug)]
pub enum Verdict {
    /// Answer at once with this reply.
    Reply(Value),
    /// Run it on the window's engine ([`run`]).
    Run(Admitted),
    /// Hold it until the person allows ([`run`]) or denies it.
    Ask(Admitted, Question),
}

fn refusal(code: &str, command: &str, why: String, instead: &str) -> Value {
    failure(&crate::gate::refusal(code, command, &why, instead))
}

fn agent(policy: &Grant) -> Principal<'_> {
    Principal::RemoteAgent {
        grant: policy,
        client: CLIENT,
    }
}

/// Decide one request on the window's session, under `policy` (the
/// window's [`grant`]). While the person holds `window` (typing, dragging,
/// a dialog) anything but a read or a dry run is refused
/// ([`front::busy`]), before a person would be asked.
pub fn admit(
    session: &Session,
    policy: &Grant,
    window: &dyn WindowHost,
    method: &str,
    params: &Value,
) -> Verdict {
    let engine = session.engine();
    let current_doc = document_id(session);
    match method {
        REVISION => {
            session.observe_live_document(&current_doc);
            return Verdict::Reply(json!({"ok": true, "result": {
                "revision": engine.revision(),
                "document_id": current_doc,
                "can_undo": engine.can_undo(),
                "can_redo": engine.can_redo(),
            }}));
        }
        SUBSCRIBE => {
            session.observe_live_document(&current_doc);
            return Verdict::Reply(json!({"ok": true, "result": {
                "document_id": current_doc,
                "revision": engine.revision(),
                "in_progress": window.busy().is_some(),
            }}));
        }
        CALL => {}
        other => {
            let shown: String = other.chars().take(64).collect();
            return Verdict::Reply(json!({"ok": false, "error": {
                "code": "live.unknown_method",
                "message": format!("unknown method {shown}: use {CALL}, {REVISION}, or {SUBSCRIBE}"),
            }}));
        }
    }
    let (expected_doc, cleaned_params) = strip_expected_document_id(params);
    let call = match serde_json::from_value::<Call>(cleaned_params) {
        Ok(call) => call,
        Err(error) => {
            return Verdict::Reply(refusal(
                "malformed_request",
                CALL,
                format!("it is not a call: {error}. Nothing was changed."),
                "Send {entry, params, expected_revision?, dry_run?}.",
            ));
        }
    };
    let target = match front::read(&call) {
        Ok(target) => target,
        Err(error) => return Verdict::Reply(failure(&error)),
    };
    let class = target.request.effective_class();
    let is_read_only_call = matches!(class, Class::Read | Class::Show) && target.expected.is_none();
    let mut admitted = Admitted {
        subject: target.request.subject(),
        call,
        class,
        policy: policy.clone(),
        opening: engine.opening(),
        board_id: session.board_id().map(str::to_owned),
        asked: false,
        native_export: None,
    };
    if let Some(expected_doc) = &expected_doc
        && expected_doc != &current_doc
    {
        return Verdict::Reply(refusal(
            "stale_revision",
            admitted.subject,
            format!(
                "The active project or board changed (expected document `{expected_doc}`, active `{current_doc}`). Nothing was changed."
            ),
            "Read the active board's revision or subscribe again before sending edits.",
        ));
    }
    if let Some(busy) = front::busy(window, admitted.subject, class, admitted.call.dry_run) {
        return Verdict::Reply(failure(&busy));
    }
    if is_read_only_call {
        session.observe_live_document(&current_doc);
    } else if expected_doc.is_none() && session.live_document_mismatch(&current_doc) {
        return Verdict::Reply(refusal(
            "stale_revision",
            admitted.subject,
            format!(
                "The active project or board changed to `{current_doc}` since it was last read. Nothing was changed."
            ),
            "Read the active board's revision or subscribe again before sending edits.",
        ));
    }
    match session.decide(&agent(policy), &admitted.call) {
        Decision::Run => {
            if let Some(expected) = target.expected
                && let Err(stale) = engine.check_revision(expected)
                && (admitted.call.dry_run || !session.can_rebase(&target.request, expected))
            {
                return Verdict::Reply(failure(&front::from_diagnostic(stale.diagnostic())));
            }
            session.observe_live_document(&current_doc);
            Verdict::Run(admitted)
        }
        // A dry run keeps nothing, so what would ask a person runs.
        Decision::Ask(_) if admitted.call.dry_run => {
            if let Some(expected) = target.expected
                && let Err(stale) = engine.check_revision(expected)
            {
                return Verdict::Reply(failure(&front::from_diagnostic(stale.diagnostic())));
            }
            session.observe_live_document(&current_doc);
            Verdict::Run(admitted)
        }
        Decision::Ask(question) => {
            // A change a person must allow never rebases onto another state,
            // so a stale revision is refused before asking.
            if let Some(expected) = target.expected
                && let Err(stale) = engine.check_revision(expected)
            {
                return Verdict::Reply(failure(&front::from_diagnostic(stale.diagnostic())));
            }
            if let crate::Request::ExportNative(params) = target.request {
                admitted.native_export = Some(Arc::new(NativeExportReview {
                    revision: engine.revision(),
                    document: engine.document().clone(),
                    checks: *engine.check_settings(),
                    context: engine.context().cloned(),
                    params,
                }));
            }
            admitted.asked = true;
            session.observe_live_document(&current_doc);
            Verdict::Ask(admitted, question)
        }
        Decision::Refuse(refused) => Verdict::Reply(failure(&refused)),
    }
}

/// Run an admitted call on the window's session and answer with the
/// compact reply. The front door gates it again under the grant it was
/// admitted with (a held one as allowed: the host runs it only on the
/// person's Allow) and checks the revision again: the person may have
/// edited while it waited. `window` runs the `view` entries and holds the
/// busy rule again.
pub fn run(session: &mut Session, admitted: &Admitted, window: &mut dyn WindowHost) -> Value {
    if admitted.opening != session.engine().opening()
        || admitted.board_id.as_deref() != session.board_id()
    {
        let code = if admitted.asked {
            "live.stale_approval"
        } else {
            "stale_revision"
        };
        return refusal(
            code,
            admitted.subject(),
            "Another project or board became active after this request was admitted. Nothing was changed."
                .into(),
            "Read the active board's revision or subscribe again, then send the request for the board open now.",
        );
    }
    if admitted
        .native_export()
        .is_some_and(|review| !review.matches(session.engine()))
    {
        return refusal(
            "live.stale_approval",
            admitted.subject(),
            "The board or its check settings changed after the export was requested.".into(),
            "Request the export again to review the current board.",
        );
    }
    let mut no_one = NoOne;
    let mut allowed = AlreadyAllowed;
    let asker: &mut dyn Asker = if admitted.asked {
        &mut allowed
    } else {
        &mut no_one
    };
    let cx = CallCx {
        who: agent(&admitted.policy),
        asker,
        verbose: false,
        window: Some(window),
    };
    front::envelope(session.call(cx, admitted.call.clone()))
}

/// A bridge's connection to the window: one authenticated connection, kept
/// open and reopened after a failure. A request whose reply was lost is
/// never sent again.
pub struct Client {
    port: u16,
    token: ClientToken,
    next_id: u64,
    connection: Option<(BufReader<Reply>, TcpStream)>,
}

/// Reads a reply for as long as the window takes, unless the call it is for
/// is cancelled.
struct Reply(TcpStream);

impl Read for Reply {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        /// How often a waiting read looks for a cancellation.
        const POLL: Duration = Duration::from_millis(50);
        self.0.set_read_timeout(Some(POLL))?;
        loop {
            if sparksmith_generators::cancel::requested() {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            match self.0.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Client {
    /// The window on `port`, or the one the discovery file names, with
    /// `token`, else the app's `CONTROL_TOKEN`, else its token file.
    pub fn find(app: &App, port: Option<u16>, token: Option<&str>) -> Result<Self, String> {
        let port = port.or_else(|| app.read_current_port()).ok_or(concat!(
            "no ",
            sparksmith_core::product_name!(),
            " window has live MCP on: in ",
            sparksmith_core::product_name!(),
            ", choose Help › Connect AI assistants… and turn it on"
        ))?;
        let token = app.client_token(port, token).ok_or_else(|| {
            format!(
                "no token for the {} window on port {port}: turn live MCP on in that window, or give SPARKSMITH_CONTROL_TOKEN",
                sparksmith_core::product::NAME
            )
        })?;
        Ok(Self::with_token(port, token))
    }

    pub fn with_token(port: u16, token: ClientToken) -> Self {
        Self {
            port,
            token,
            next_id: 0,
            connection: None,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Send one request and wait for its reply line (`{ok, result | error}`),
    /// as long as the window takes: it may wait for the person. Cancelling
    /// the call this runs for ([`sparksmith_generators::cancel`]) closes the
    /// connection, so the window drops a request it has not run yet.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let unreachable = |error: std::io::Error| {
            format!(
                "could not reach the {} window on port {}: {error}. Is live MCP still on?",
                sparksmith_core::product::NAME,
                self.port
            )
        };
        self.next_id = self.next_id.wrapping_add(1);
        let mut line = json!({"id": self.next_id, "method": method, "params": params});
        let (mut reader, mut writer) = match self.connection.take() {
            Some(connection) => connection,
            None => {
                let stream = TcpStream::connect(("127.0.0.1", self.port)).map_err(unreachable)?;
                let reply = Reply(stream.try_clone().map_err(unreachable)?);
                let reader = BufReader::new(reply);
                line["token"] = Value::String(self.token.token.clone());
                (reader, stream)
            }
        };
        let mut bytes = serde_json::to_vec(&line).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        writer.write_all(&bytes).map_err(unreachable)?;
        let lost = |why: &str| {
            format!(
                "no reply from the {} window ({why}); inspect the project before sending a change again",
                sparksmith_core::product::NAME
            )
        };
        let reply = match crate::lines::next(&mut reader, MAX_REPLY) {
            Ok(Some(crate::lines::Line::Text(text))) => text,
            Ok(Some(_)) => return Err(lost("the reply was not readable")),
            Ok(None) | Err(_) if sparksmith_generators::cancel::requested() => {
                return Err("cancelled: the connection to the window was closed".into());
            }
            Ok(None) => return Err(lost("the connection closed")),
            Err(error) => return Err(lost(&error.to_string())),
        };
        let mut reply: Value = serde_json::from_str(&reply).map_err(|e| lost(&e.to_string()))?;
        if let Some(text) = reply.get("error").and_then(Value::as_str)
            && text.starts_with("unauthorized")
        {
            return Err(self.token.explain_error(text));
        }
        if let Some(object) = reply.as_object_mut() {
            object.remove("id");
        }
        self.connection = Some((reader, writer));
        Ok(reply)
    }
}

/// Snapshot reported in the reply to `control.subscribe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolidCraftDocument {
    pub document_id: String,
    pub revision: u64,
    pub in_progress: bool,
}

/// Feature-level diff carried by `control.subscribe {"changes": true}` events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolidCraftFeatureDiff {
    pub since: u64,
    pub features: FeatureChanges,
}

/// A live change event pushed by a linked SolidCraft (or Sparksmith) control
/// channel after `control.subscribe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolidCraftChangeEvent {
    pub event: String,
    pub document_id: String,
    pub revision: u64,
    pub in_progress: bool,
    pub changes: Option<SolidCraftFeatureDiff>,
}

/// Incoming live notifications delivered by [`SolidCraftWatch`].
#[derive(Clone, Debug, PartialEq)]
pub enum SolidCraftWatchEvent {
    Changed(SolidCraftChangeEvent),
    EventsDropped { count: u64 },
    Custom { event: String, params: Value },
    Disconnected { reason: String },
}

fn parse_feature_refs(value: Option<&Value>) -> Vec<FeatureRef> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(FeatureRef {
                        id: item.get("id")?.as_u64()?,
                        component: item.get("component")?.as_u64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_feature_diff(value: &Value) -> Option<SolidCraftFeatureDiff> {
    let since = value.get("since")?.as_u64()?;
    let features_obj = value.get("features")?;
    Some(SolidCraftFeatureDiff {
        since,
        features: FeatureChanges {
            created: parse_feature_refs(features_obj.get("created")),
            changed: parse_feature_refs(features_obj.get("changed")),
            deleted: parse_feature_refs(features_obj.get("deleted")),
        },
    })
}

fn parse_watch_event(line: &Value) -> Option<SolidCraftWatchEvent> {
    let event = line.get("event")?.as_str()?;
    let params = line.get("params").cloned().unwrap_or(Value::Null);
    if event == "events.dropped" {
        let count = params.get("count").and_then(Value::as_u64).unwrap_or(0);
        return Some(SolidCraftWatchEvent::EventsDropped { count });
    }
    if let (Some(document_id), Some(revision)) = (
        params.get("document_id").and_then(Value::as_str),
        params.get("revision").and_then(Value::as_u64),
    ) {
        let in_progress = params
            .get("in_progress")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let changes = params.get("changes").and_then(parse_feature_diff);
        return Some(SolidCraftWatchEvent::Changed(SolidCraftChangeEvent {
            event: event.to_owned(),
            document_id: document_id.to_owned(),
            revision,
            in_progress,
            changes,
        }));
    }
    Some(SolidCraftWatchEvent::Custom {
        event: event.to_owned(),
        params,
    })
}

/// Live loopback subscriber to a running SolidCraft `v0.64.0` control server
/// (Slice B7). Sends `control.subscribe {"changes": true}` on connect and
/// streams pushed `design.changed` / `events.dropped` notifications into a
/// non-blocking channel so the desktop UI can react without polling disk.
pub struct SolidCraftWatch {
    port: u16,
    initial: SolidCraftDocument,
    events: Receiver<SolidCraftWatchEvent>,
    connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    stream: TcpStream,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for SolidCraftWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolidCraftWatch")
            .field("port", &self.port)
            .field("initial", &self.initial)
            .field("connected", &self.is_connected())
            .finish_non_exhaustive()
    }
}

impl SolidCraftWatch {
    /// Discover a running SolidCraft (or custom `app`) loopback server via its
    /// discovery/token files or environment overrides and subscribe.
    pub fn discover(
        app: &App,
        port: Option<u16>,
        token: Option<&str>,
        changes: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let port = port.or_else(|| app.read_current_port()).ok_or_else(|| {
            format!(
                "no {} window has its control channel open (default port {})",
                app.name, app.default_port
            )
        })?;
        let token = app
            .client_token(port, token)
            .ok_or_else(|| format!("no control token found for {} on port {port}", app.name))?;
        Self::connect(port, token, changes, wake)
    }

    /// Connect to a loopback control server on `127.0.0.1:port`, authenticate
    /// with `token`, and issue `control.subscribe {"changes": changes}`.
    pub fn connect(
        port: u16,
        token: ClientToken,
        changes: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let unreachable = |error: std::io::Error| {
            format!(
                "could not reach {} on 127.0.0.1:{port}: {error}",
                token.app.name
            )
        };
        let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(unreachable)?;
        let read_stream = stream.try_clone().map_err(unreachable)?;
        read_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(unreachable)?;
        let req = json!({
            "id": 1,
            "method": SUBSCRIBE,
            "params": {"changes": changes},
            "token": token.token,
        });
        let mut bytes = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        stream.write_all(&bytes).map_err(unreachable)?;

        let mut reader = BufReader::new(read_stream);
        let reply_line = match crate::lines::next(&mut reader, MAX_REPLY) {
            Ok(Some(crate::lines::Line::Text(text))) => text,
            Ok(Some(_)) => return Err("unreadable control.subscribe reply".into()),
            Ok(None) => return Err("control channel closed before control.subscribe reply".into()),
            Err(error) => return Err(format!("control.subscribe read failed: {error}")),
        };
        let reply: Value = serde_json::from_str(&reply_line)
            .map_err(|e| format!("invalid control.subscribe JSON reply: {e}"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            if let Some(text) = reply.get("error").and_then(Value::as_str) {
                if text.starts_with("unauthorized") {
                    return Err(token.explain_error(text));
                }
                return Err(format!("control.subscribe refused: {text}"));
            }
            return Err(format!("control.subscribe refused: {reply}"));
        }
        let result = reply
            .get("result")
            .ok_or_else(|| format!("control.subscribe reply missing result: {reply}"))?;
        let document_id = result
            .get("document_id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("control.subscribe reply missing document_id: {reply}"))?
            .to_owned();
        let revision = result
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("control.subscribe reply missing revision: {reply}"))?;
        let in_progress = result
            .get("in_progress")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let initial = SolidCraftDocument {
            document_id,
            revision,
            in_progress,
        };

        // Switch to short poll timeout on the background stream reader so
        // `stop` is observed promptly even if the peer is quiet.
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(200)));

        let (tx, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(true));
        let worker_stop = Arc::clone(&stop);
        let worker_connected = Arc::clone(&connected);
        let handle = std::thread::Builder::new()
            .name("sparksmith-solidcraft-watch".into())
            .spawn(move || {
                let mut reason = String::from("closed");
                while !worker_stop.load(Ordering::Acquire) {
                    match crate::lines::next(&mut reader, MAX_REPLY) {
                        Ok(Some(crate::lines::Line::Text(text))) => {
                            if let Ok(value) = serde_json::from_str::<Value>(&text)
                                && let Some(event) = parse_watch_event(&value)
                            {
                                if tx.send(event).is_err() {
                                    break;
                                }
                                wake();
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            reason = "peer closed control stream".into();
                            break;
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(err) => {
                            reason = err.to_string();
                            break;
                        }
                    }
                }
                worker_connected.store(false, Ordering::Release);
                if !worker_stop.load(Ordering::Acquire) {
                    let _ = tx.send(SolidCraftWatchEvent::Disconnected { reason });
                    wake();
                }
            })
            .map_err(|e| format!("failed to spawn solidcraft watch thread: {e}"))?;

        Ok(Self {
            port,
            initial,
            events,
            connected,
            stop,
            stream,
            reader: Some(handle),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Document snapshot returned when the subscription opened.
    pub fn initial(&self) -> &SolidCraftDocument {
        &self.initial
    }

    /// Whether the underlying loopback stream is still open.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Drain all queued live notifications without blocking (UI frame loop).
    pub fn poll(&self) -> Vec<SolidCraftWatchEvent> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(event);
        }
        out
    }

    /// Wait up to `timeout` for the next live notification.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<SolidCraftWatchEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Close the subscription stream and join the background reader thread.
    pub fn disconnect(mut self) {
        self.shutdown_inner();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }

    fn shutdown_inner(&self) {
        self.stop.store(true, Ordering::Release);
        self.connected.store(false, Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

impl Drop for SolidCraftWatch {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Ask a running SolidCraft window over its loopback control channel to reload
/// its linked components (`engine.execute component.update_links`) after a
/// reviewed board publish (Slice B7).
pub fn notify_solidcraft_update_links(port: u16, token: ClientToken) -> Result<Value, String> {
    let mut client = Client::with_token(port, token);
    client.call(
        "engine.execute",
        json!({"command": "component.update_links", "params": {}}),
    )
}

#[cfg(test)]
mod tests;
