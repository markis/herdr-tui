//! Run a pane's program in a herdr-core terminal instead of a local PTY.
//!
//! Every pane shares one multiplexed `CoreClient` over a single `hc connect`
//! child. Each pane's attach stream feeds its read callback exactly as PTY
//! output does; the connection's event subscription is a second source of
//! pane exit and keeps pids current.
//!
//! Terminals are started with `keep`: when core loses the program (holder died,
//! signal, core restart) the pane stays, refuses input, and reattaches to the
//! fresh shell core starts in its place.

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        mpsc as std_mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use portable_pty::CommandBuilder;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::api::schema::ServerBackend;
use crate::core_client::{
    error_kind, ClientOptions, CoreClient, CoreNotification, EventHandler, StreamEvent,
    StreamHandle, StreamHandler, CONNECTION_LOST, FEATURE_AUTOMATIC_INPUT,
};
use crate::platform::ChildExitReason;
use crate::pty::actor::PtyReadResult;

pub(crate) const BACKEND_ENV_VAR: &str = "HERDR_CORE_BACKEND";
/// `1` or `0` overrides `[core] share_layout`, as `HERDR_CORE_BACKEND` does `[core] enabled`.
pub(crate) const SHARE_LAYOUT_ENV_VAR: &str = "HERDR_SHARE_LAYOUT";
/// `1` makes a server that cannot use herdr-core exit instead of starting on PTYs.
pub(crate) const REQUIRED_ENV_VAR: &str = "HERDR_CORE_REQUIRED";
pub(crate) const SESSION_ENV_VAR: &str = "HERDR_CORE_SESSION";
/// Path to the `hc` binary, for callers whose PATH does not carry it.
pub(crate) const BIN_ENV_VAR: &str = "HERDR_CORE_BIN";
/// Test support: give each `XDG_RUNTIME_DIR` its own core state, so isolated
/// test servers do not contend for one session's state directory.
pub(crate) const ISOLATE_ENV_VAR: &str = "HERDR_CORE_STATE_FROM_RUNTIME_DIR";
const ISOLATED_SESSION: &str = "t";
/// In-process unit tests use this scratch session unless `HERDR_CORE_SESSION` names another.
#[cfg(test)]
const UNIT_TEST_SESSION: &str = "herdr-test";
/// `herdr-core` first: `hc machine add --install` always installs it, but adds `hc` only when
/// no other `hc` exists, so a bare `hc` may be another tool.
const BIN_NAMES: [&str; 2] = ["herdr-core", "hc"];
const INSTALL_DIR: &str = ".local/bin";
const REQUIRED_FEATURES: [&str; 4] = ["framed", "attach", "events", FEATURE_AUTOMATIC_INPUT];

// Starting a core on first connect can be slow on a loaded machine.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
// An exit event can overtake the stream's last output; the stream's own CLOSE gets this long to win.
const EVENT_EXIT_GRACE: Duration = Duration::from_secs(1);
const EARLY_EXIT_READ_LINES: u64 = 1000;
const STDERR_KEEP_BYTES: usize = 4096;
const STDERR_WAIT: Duration = Duration::from_secs(1);
/// Which herdr session a terminal belongs to: that session's data directory.
const SESSION_LABEL: &str = "herdr.session";
/// The terminal's own key, saved with its pane so a later server can find it.
const TERMINAL_LABEL: &str = "herdr.terminal";
const ADOPT_HISTORY_LINES: u64 = 10_000;
/// Close reasons that end a kept terminal for good; any other close may be a loss.
const FINAL_CLOSE_REASONS: &[&str] = &["exited", "killed"];
pub(crate) const LOST_INPUT_MESSAGE: &str = "terminal lost, waiting for its new shell";

type ReadCallback = Box<dyn FnMut(&[u8]) -> PtyReadResult + Send + 'static>;
/// Told when core loses the pane's program and when its fresh shell is attached.
pub(crate) type LifecycleCallback = Box<dyn Fn(CoreLifecycle) + Send + Sync + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoreLifecycle {
    /// The program is gone; the terminal waits for core to start a new shell.
    Lost,
    /// A fresh shell replaced the lost program and the pane is attached to it.
    Restarted { pid: Option<u32> },
}

/// The backend a server chose at start.
#[derive(Clone, Debug)]
enum Selection {
    Pty { warning: Option<String> },
    Core { target: Target, version: String },
}

static SELECTION: OnceLock<Selection> = OnceLock::new();

/// Whether panes run on core: the server's choice, or before one the environment alone.
pub(crate) fn enabled() -> bool {
    match SELECTION.get() {
        Some(selection) => matches!(selection, Selection::Core { .. }),
        None => backend_override(std::env::var_os(BACKEND_ENV_VAR).as_deref()) == Some(true),
    }
}

/// `HERDR_CORE_BACKEND=1` or `0` wins over the config; any other value is ignored.
fn backend_override(value: Option<&OsStr>) -> Option<bool> {
    bool_override(value)
}

fn bool_override(value: Option<&OsStr>) -> Option<bool> {
    match value?.to_str()? {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn backend_requested(env_value: Option<&OsStr>, config_enabled: bool) -> bool {
    backend_override(env_value).unwrap_or(config_enabled)
}

/// `[core] share_layout`, unless `HERDR_SHARE_LAYOUT` is `1` or `0`.
pub(crate) fn share_layout_requested(config_share_layout: bool) -> bool {
    share_layout_from(
        std::env::var_os(SHARE_LAYOUT_ENV_VAR).as_deref(),
        config_share_layout,
    )
}

fn share_layout_from(env_value: Option<&OsStr>, config_share_layout: bool) -> bool {
    bool_override(env_value).unwrap_or(config_share_layout)
}

/// Whether this server must run on core or not start at all.
pub(crate) fn required() -> bool {
    bool_override(std::env::var_os(REQUIRED_ENV_VAR).as_deref()) == Some(true)
}

const SHARED_LAYOUT_UNDECIDED: u8 = 0;
const SHARED_LAYOUT_OFF: u8 = 1;
const SHARED_LAYOUT_ON: u8 = 2;

static SHARED_LAYOUT: AtomicU8 = AtomicU8::new(SHARED_LAYOUT_UNDECIDED);

/// Records whether the server keeps its workspaces in the shared document.
pub(crate) fn note_shared_layout(active: bool) {
    let state = if active {
        SHARED_LAYOUT_ON
    } else {
        SHARED_LAYOUT_OFF
    };
    SHARED_LAYOUT.store(state, Ordering::Relaxed);
}

/// `None` until the app has decided, which happens after the API socket already answers.
pub(crate) fn shared_layout_state() -> Option<bool> {
    shared_layout_from_state(SHARED_LAYOUT.load(Ordering::Relaxed))
}

fn shared_layout_from_state(state: u8) -> Option<bool> {
    match state {
        SHARED_LAYOUT_OFF => Some(false),
        SHARED_LAYOUT_ON => Some(true),
        _ => None,
    }
}

/// The herdr-core binary this process would use, if any.
pub(crate) fn resolve_core_bin() -> Option<PathBuf> {
    resolve_bin(
        std::env::var_os(BIN_ENV_VAR),
        std::env::var_os("PATH"),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

/// Whether a server started now from this environment would ask for the core backend.
pub(crate) fn requested(config_enabled: bool) -> bool {
    backend_requested(std::env::var_os(BACKEND_ENV_VAR).as_deref(), config_enabled)
}

/// Chooses the server's backend once, probing hc when core is requested.
/// Returns a startup warning when core was requested but cannot be used.
pub(crate) fn start(config_enabled: bool) -> Option<String> {
    let requested = backend_requested(std::env::var_os(BACKEND_ENV_VAR).as_deref(), config_enabled);
    let selection = if requested {
        select_core()
    } else {
        Selection::Pty { warning: None }
    };
    match &selection {
        Selection::Core { target, version } => info!(
            bin = %target.bin.display(),
            session = target.session,
            version,
            "panes run on herdr-core"
        ),
        Selection::Pty {
            warning: Some(warning),
        } => warn!("{warning}"),
        Selection::Pty { warning: None } => debug!("panes run on local PTYs"),
    }
    let warning = match &selection {
        Selection::Pty { warning } => warning.clone(),
        Selection::Core { .. } => None,
    };
    if SELECTION.set(selection).is_err() {
        warn!("herdr-core backend was already chosen; keeping the first choice");
    }
    warning
}

fn select_core() -> Selection {
    let fallback = |problem: String| Selection::Pty {
        warning: Some(format!(
            "{}{problem}; panes use local PTYs",
            crate::config::CORE_BACKEND_DIAGNOSTIC_PREFIX
        )),
    };
    let target = match Target::from_env() {
        Ok(target) => target,
        Err(problem) => return fallback(problem),
    };
    let connection = match Connection::open(target.clone()) {
        Ok(connection) => connection,
        Err(err) => return fallback(err.to_string()),
    };
    let version = connection.client.version().to_owned();
    let missing = REQUIRED_FEATURES
        .into_iter()
        .filter(|feature| !connection.client.has_feature(feature))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return fallback(format!(
            "hc {version} at {} lacks {}",
            target.bin.display(),
            missing.join(", ")
        ));
    }
    *lock(&CONNECTION) = Some(connection);
    Selection::Core { target, version }
}

/// The warning a server gave at start for falling back to PTYs.
pub(crate) fn startup_warning() -> Option<String> {
    match SELECTION.get()? {
        Selection::Pty { warning } => warning.clone(),
        Selection::Core { .. } => None,
    }
}

pub(crate) fn server_backend() -> ServerBackend {
    match SELECTION.get() {
        Some(Selection::Core { target, version }) => ServerBackend {
            kind: "core".into(),
            core_version: Some(version.clone()),
            core_session: Some(target.session.clone()),
            warning: None,
        },
        Some(Selection::Pty { warning }) => ServerBackend::pty(warning.clone()),
        None => ServerBackend::pty(None),
    }
}

/// `HERDR_CORE_BIN`, else for each name in `BIN_NAMES`: on PATH, then in the install dir.
fn resolve_bin(
    explicit: Option<OsString>,
    path: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    let dirs = path
        .iter()
        .flat_map(std::env::split_paths)
        .chain(home.map(|home| home.join(INSTALL_DIR)))
        .collect::<Vec<_>>();
    BIN_NAMES
        .iter()
        .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
        .find(|candidate| is_executable(candidate))
}

pub(crate) fn core_bin_missing() -> String {
    format!(
        "neither herdr-core nor hc was found (set {BIN_ENV_VAR}, put herdr-core on PATH or install it to ~/{INSTALL_DIR}, for example with `hc machine add <host> --install` from the machine that connects here)"
    )
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Precedence: isolated test state, then `HERDR_CORE_SESSION`, then the herdr session's own
/// name, with `-dev` for debug builds so they never land in a release build's sessions.
fn core_session(
    isolated: bool,
    explicit: Option<String>,
    herdr_session: Option<&str>,
    dev_build: bool,
) -> String {
    // Core socket names include the session; deep test directories hit the OS path limit.
    if isolated {
        return ISOLATED_SESSION.to_owned();
    }
    if let Some(explicit) = explicit.filter(|name| !name.is_empty()) {
        return explicit;
    }
    let name = herdr_session.unwrap_or(crate::session::DEFAULT_SESSION_NAME);
    if dev_build {
        format!("{name}-dev")
    } else {
        name.to_owned()
    }
}

fn session_label() -> String {
    crate::session::data_dir().display().to_string()
}

/// Unique across servers and restarts: time, this process and a counter.
fn new_terminal_key() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros())
        .unwrap_or(0);
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("hk_{micros:x}_{:x}_{counter:x}", std::process::id())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What `terminal.run` needs, captured before the command builder is consumed.
pub(crate) struct RunRequest {
    argv: Vec<String>,
    cwd: Option<String>,
    env: serde_json::Map<String, Value>,
}

impl RunRequest {
    pub(crate) fn from_command(cmd: &CommandBuilder) -> Self {
        let argv = if cmd.is_default_prog() {
            Vec::new()
        } else {
            cmd.get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        let cwd = cmd.get_cwd().map(|cwd| cwd.to_string_lossy().into_owned());
        let env = cmd
            .iter_full_env_as_str()
            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
            .collect();
        Self { argv, cwd, env }
    }
}

/// Which core a connection reaches, from this process's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) bin: PathBuf,
    pub(crate) session: String,
    pub(crate) state_home: Option<PathBuf>,
}

pub(crate) type CoreTarget = Target;

impl Target {
    pub(crate) fn from_env() -> Result<Self, String> {
        let bin = resolve_core_bin().ok_or_else(core_bin_missing)?;
        let state_home = isolated_state_home();
        Ok(Self {
            bin,
            session: session_from_env(),
            state_home,
        })
    }
}

fn isolated_state_home() -> Option<PathBuf> {
    std::env::var_os(ISOLATE_ENV_VAR)
        .is_some_and(|value| value == "1")
        .then(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .flatten()
        .map(|runtime_dir| PathBuf::from(runtime_dir).join("hc-state"))
}

/// The hc session a server started with this process's environment would use.
pub(crate) fn session_from_env() -> String {
    let explicit = std::env::var(SESSION_ENV_VAR).ok();
    #[cfg(test)]
    let explicit = explicit.or_else(|| Some(UNIT_TEST_SESSION.to_owned()));
    core_session(
        isolated_state_home().is_some(),
        explicit,
        crate::session::active_name().as_deref(),
        cfg!(debug_assertions),
    )
}

static CONNECTION: Mutex<Option<Arc<Connection>>> = Mutex::new(None);

/// The process-wide connection, rebuilt when it was lost or the target changed.
fn connection() -> io::Result<Arc<Connection>> {
    let target = match SELECTION.get() {
        Some(Selection::Core { target, .. }) => target.clone(),
        _ => Target::from_env()
            .map_err(|problem| io::Error::new(io::ErrorKind::NotFound, problem))?,
    };
    let mut current = lock(&CONNECTION);
    if let Some(connection) = current.as_ref() {
        if !connection.client.is_closed() && connection.target == target {
            return Ok(Arc::clone(connection));
        }
        if let Some(reason) = connection.client.closed_reason() {
            debug!(%reason, "replacing closed herdr-core connection");
        }
    }
    *current = None;
    let connection = Connection::open(target)?;
    *current = Some(Arc::clone(&connection));
    Ok(connection)
}

struct Connection {
    client: CoreClient,
    target: Target,
    child: Mutex<Child>,
    panes: Mutex<HashMap<String, Arc<PaneLife>>>,
}

impl Connection {
    fn open(target: Target) -> io::Result<Arc<Self>> {
        let mut command = Command::new(&target.bin);
        command.args(["connect", "--session", &target.session]);
        if let Some(state_home) = &target.state_home {
            command.env("XDG_STATE_HOME", state_home);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("cannot start herdr-core ({}): {err}", target.bin.display()),
                )
            })?;
        let stderr = child.stderr.take().map(StderrLog::start);
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("hc connect has no stdin or stdout"));
        };
        let options = ClientOptions {
            call_timeout: CALL_TIMEOUT,
        };
        let client = match CoreClient::connect(Box::new(stdout), Box::new(stdin), options) {
            Ok(client) => client,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                // hc explains a failed connection on stderr.
                let reason = stderr.map(StderrLog::finish).unwrap_or_default();
                let reason = if reason.trim().is_empty() {
                    err.to_string()
                } else {
                    reason.trim().to_owned()
                };
                return Err(io::Error::new(
                    err.kind(),
                    format!("herdr-core did not answer: {reason}"),
                ));
            }
        };
        if !client.has_feature(FEATURE_AUTOMATIC_INPUT) {
            warn!("herdr-core lacks automatic_input; terminal replies are sent as typed input");
        }
        let connection = Arc::new(Self {
            client,
            target,
            child: Mutex::new(child),
            panes: Mutex::new(HashMap::new()),
        });
        connection.subscribe();
        if let Some(watch) = doc_watch() {
            watch.mark(true);
        }
        mark_terminals_changed();
        debug!(
            session = connection.target.session,
            "connected to herdr-core"
        );
        Ok(connection)
    }

    fn subscribe(self: &Arc<Self>) {
        let connection = Arc::downgrade(self);
        let handler: EventHandler = Box::new(move |notification| {
            let Some(connection) = connection.upgrade() else {
                return;
            };
            match notification {
                CoreNotification::Event(event) => connection.on_event(&event),
                CoreNotification::Missed(snapshot) => connection.on_missed(&snapshot),
                CoreNotification::Heartbeat(_) | CoreNotification::Closed(_) => {}
            }
        });
        if let Err(err) = self.client.subscribe(json!({}), handler) {
            warn!(%err, "herdr-core events unavailable; pane exits rely on attach streams");
        }
    }

    fn pane(&self, address: &str) -> Option<Arc<PaneLife>> {
        lock(&self.panes).get(address).cloned()
    }

    fn on_event(&self, event: &Value) {
        if event.get("type").and_then(Value::as_str) == Some("doc") {
            on_doc_event(event);
            return;
        }
        mark_terminals_changed();
        let Some(pane) = event
            .get("terminal")
            .and_then(Value::as_str)
            .and_then(|address| self.pane(address))
        else {
            return;
        };
        let data = event.get("data").unwrap_or(&Value::Null);
        match event.get("type").and_then(Value::as_str) {
            Some("restarted") => pane.reattach_later(pid_of(data)),
            Some("lost") => pane.enter_lost(),
            Some("finished") => pane.finish_after_grace(exit_reason(data), true),
            Some("removed") => pane.finish_after_grace(ChildExitReason::Interrupted, false),
            _ => {}
        }
    }

    /// A fresh snapshot after falling behind: apply what the skipped events would have.
    fn on_missed(&self, snapshot: &Value) {
        // Snapshots carry no documents, and changes while behind are not replayed.
        if let Some(watch) = doc_watch() {
            watch.mark(false);
        }
        mark_terminals_changed();
        let terminals = snapshot
            .get("terminals")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // Absent terminals are left to their streams: one created after the snapshot is not gone.
        for terminal in terminals {
            let Some(pane) = terminal
                .get("address")
                .and_then(Value::as_str)
                .and_then(|address| self.pane(address))
            else {
                continue;
            };
            if terminal.get("state").and_then(Value::as_str) == Some("finished") {
                pane.finish_after_grace(exit_reason(terminal), true);
                continue;
            }
            match pid_of(terminal) {
                None => pane.enter_lost(),
                Some(pid) if pane.is_lost() => pane.reattach_later(Some(pid)),
                Some(pid) => pane.set_pid(Some(pid)),
            }
        }
    }

    /// Adds a pane to event routing unless its exit was already reported.
    fn register(&self, pane: &Arc<PaneLife>) {
        let mut panes = lock(&self.panes);
        if lock(&pane.exit).is_some() {
            panes.insert(pane.address.clone(), Arc::clone(pane));
        }
    }

    fn unregister(&self, pane: &Arc<PaneLife>) {
        let mut panes = lock(&self.panes);
        if panes
            .get(&pane.address)
            .is_some_and(|registered| Arc::ptr_eq(registered, pane))
        {
            panes.remove(&pane.address);
        }
    }

    /// A terminal call whose failure only matters for logging.
    fn call_terminal(&self, method: &str, address: &str) {
        let params = json!({"terminal": address});
        match self
            .client
            .call_with_timeout(method, params, SHUTDOWN_TIMEOUT)
        {
            Ok(_) => {}
            Err(err) if error_kind(&err) == Some("not_found") => {}
            Err(err) => debug!(method, address, %err, "herdr-core terminal call failed"),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.client.shutdown();
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Drains `hc connect`'s stderr so it never stalls, keeping the start for error messages.
struct StderrLog {
    kept: Arc<Mutex<String>>,
    done: std_mpsc::Receiver<()>,
}

impl StderrLog {
    fn start(stderr: impl Read + Send + 'static) -> Self {
        let kept = Arc::new(Mutex::new(String::new()));
        let (done_tx, done) = std_mpsc::channel();
        let writer = Arc::clone(&kept);
        let spawned = crate::thread_spawn::spawn_named("herdr-core-stderr", move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else {
                    break;
                };
                debug!(line, "hc connect stderr");
                let mut kept = lock(&writer);
                if kept.len() < STDERR_KEEP_BYTES {
                    kept.push_str(&line);
                    kept.push('\n');
                }
            }
            let _ = done_tx.send(());
        });
        if let Err(err) = spawned {
            debug!(%err, "cannot drain hc connect stderr");
        }
        Self { kept, done }
    }

    /// What hc wrote, once it closed stderr or a short wait passed.
    fn finish(self) -> String {
        let _ = self.done.recv_timeout(STDERR_WAIT);
        let kept = lock(&self.kept).clone();
        kept
    }
}

fn pid_of(terminal: &Value) -> Option<u32> {
    terminal
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
}

/// Maps a terminal record, `finished` data or CLOSE reason to how the pane ended.
fn exit_reason(value: &Value) -> ChildExitReason {
    match value.get("reason").and_then(Value::as_str) {
        Some("exited") => ChildExitReason::Exited,
        Some(_) => ChildExitReason::Interrupted,
        None => ChildExitReason::WaitFailed,
    }
}

/// One pane's terminal, shared by its I/O handle, its stream handlers and event routing.
struct PaneLife {
    pane_id: u32,
    address: String,
    key: String,
    connection: Arc<Connection>,
    pid: Arc<AtomicU32>,
    /// False once the pane ended or is being shut down.
    accepting: AtomicBool,
    exit: Mutex<Option<oneshot::Sender<ChildExitReason>>>,
    /// The current attach stream; None while lost or after the program ended early.
    stream: Mutex<Option<StreamHandle>>,
    /// Bumped on every attach, so a replaced stream's close is ignored.
    generation: AtomicU64,
    lost: AtomicBool,
    /// Serializes loss and reattach so lifecycle reports keep their order.
    transition: Mutex<()>,
    size: Mutex<(u16, u16)>,
    on_read: Arc<Mutex<ReadCallback>>,
    on_lifecycle: LifecycleCallback,
    /// A terminal another client owns: never killed or removed, only detached from.
    detach_only: bool,
}

impl PaneLife {
    fn set_pid(&self, pid: Option<u32>) {
        self.pid.store(pid.unwrap_or(0), Ordering::Release);
    }

    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    fn ended(&self) -> bool {
        lock(&self.exit).is_none()
    }

    fn current_stream(&self) -> Option<StreamHandle> {
        lock(&self.stream).clone()
    }

    /// The program is gone but core keeps the terminal for a new shell.
    fn enter_lost(&self) {
        let _transition = lock(&self.transition);
        if self.ended() || self.lost.swap(true, Ordering::AcqRel) {
            return;
        }
        self.set_pid(None);
        lock(&self.stream).take();
        debug!(
            pane_id = self.pane_id,
            address = self.address,
            "core lost the pane's program"
        );
        if self.accepting.load(Ordering::Acquire) {
            (self.on_lifecycle)(CoreLifecycle::Lost);
        }
    }

    /// Attaches to the fresh shell off the event thread, which must stay free to route replies.
    fn reattach_later(self: &Arc<Self>, pid: Option<u32>) {
        let pane = Arc::clone(self);
        let spawned = crate::thread_spawn::spawn_named("herdr-core-reattach", move || {
            pane.reattach(pid);
        });
        if let Err(err) = spawned {
            warn!(pane_id = self.pane_id, %err, "cannot reattach restarted core terminal");
        }
    }

    fn reattach(self: &Arc<Self>, pid: Option<u32>) {
        self.enter_lost();
        let _transition = lock(&self.transition);
        if self.ended() || !self.is_lost() || !self.accepting.load(Ordering::Acquire) {
            return;
        }
        let (cols, rows) = *lock(&self.size);
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let attach = self.connection.client.attach(
            json!({"terminal": self.address, "cols": cols, "rows": rows}),
            stream_handler(Arc::clone(self), generation),
        );
        let (reply, stream) = match attach {
            Ok(attached) => attached,
            Err(err) => {
                // Lost again before the attach landed; the next `restarted` retries.
                debug!(pane_id = self.pane_id, address = self.address, %err,
                       "cannot attach to restarted core terminal");
                return;
            }
        };
        let pid = reply.get("terminal").and_then(pid_of).or(pid);
        *lock(&self.stream) = Some(stream);
        self.set_pid(pid);
        self.lost.store(false, Ordering::Release);
        debug!(
            pane_id = self.pane_id,
            address = self.address,
            ?pid,
            "attached to the restarted core terminal"
        );
        (self.on_lifecycle)(CoreLifecycle::Restarted { pid });
    }

    /// A stream closed for a reason that may be loss: core's record decides.
    fn confirm_close(self: &Arc<Self>, generation: u64, close: Value) {
        let fallback = exit_reason(&close);
        let pane = Arc::clone(self);
        let spawned = crate::thread_spawn::spawn_named("herdr-core-close", move || {
            // The `lost` or `finished` event normally follows the close at once.
            let deadline = Instant::now() + EVENT_EXIT_GRACE;
            while Instant::now() < deadline {
                if pane.ended() || pane.is_lost() || pane.stale(generation) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if pane.ended() || pane.is_lost() || pane.stale(generation) {
                return;
            }
            match pane.connection.client.call_with_timeout(
                "terminal.get",
                json!({"terminal": pane.address}),
                SHUTDOWN_TIMEOUT,
            ) {
                Ok(record) if record.get("state").and_then(Value::as_str) == Some("finished") => {
                    pane.finish(exit_reason(&record), true);
                }
                Ok(record) if record.get("keep").and_then(Value::as_bool) == Some(true) => {
                    match pid_of(&record) {
                        None => pane.enter_lost(),
                        Some(pid) => pane.reattach(Some(pid)),
                    }
                }
                Ok(_) => pane.finish(exit_reason(&close), true),
                Err(err) => {
                    debug!(pane_id = pane.pane_id, %err, "cannot read core terminal after close");
                    pane.finish(ChildExitReason::Interrupted, false);
                }
            }
        });
        if let Err(err) = spawned {
            debug!(pane_id = self.pane_id, %err, "reporting core close without confirmation");
            self.finish(fallback, true);
        }
    }

    fn stale(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) != generation
    }

    /// Reports the exit once; later reports from other sources are ignored.
    fn finish(self: &Arc<Self>, reason: ChildExitReason, remove: bool) {
        let Some(exit) = lock(&self.exit).take() else {
            return;
        };
        self.accepting.store(false, Ordering::Release);
        self.connection.unregister(self);
        debug!(
            pane_id = self.pane_id,
            address = self.address,
            ?reason,
            "core terminal ended"
        );
        let _ = exit.send(reason);
        if remove && !self.detach_only {
            let pane = Arc::clone(self);
            let spawned = crate::thread_spawn::spawn_named("herdr-core-rm", move || {
                pane.connection.call_terminal("terminal.rm", &pane.address);
            });
            if let Err(err) = spawned {
                warn!(pane_id = self.pane_id, %err, "cannot remove finished core terminal");
            }
        }
    }

    fn finish_after_grace(self: &Arc<Self>, reason: ChildExitReason, remove: bool) {
        let pane = Arc::clone(self);
        let spawned = crate::thread_spawn::spawn_named("herdr-core-exit", move || {
            std::thread::sleep(EVENT_EXIT_GRACE);
            pane.finish(reason, remove);
        });
        if let Err(err) = spawned {
            debug!(pane_id = self.pane_id, %err, "reporting core exit without grace");
            self.finish(reason, remove);
        }
    }
}

pub(crate) struct CoreTerminal {
    pub handle: CoreIoHandle,
    pub pid: Option<u32>,
    pub exit: oneshot::Receiver<ChildExitReason>,
}

#[derive(Clone)]
pub(crate) struct CoreIoHandle {
    life: Arc<PaneLife>,
}

impl CoreIoHandle {
    /// The `herdr.terminal` label that lets a later server re-adopt this terminal.
    pub(crate) fn key(&self) -> &str {
        &self.life.key
    }

    pub(crate) fn address(&self) -> &str {
        &self.life.address
    }

    /// Whether this pane only views a terminal another client owns.
    pub(crate) fn detach_only(&self) -> bool {
        self.life.detach_only
    }

    /// The program's pid on this machine, refreshed when core restarts the terminal.
    pub(crate) fn pid(&self) -> Option<u32> {
        match self.life.pid.load(Ordering::Acquire) {
            0 => None,
            pid => Some(pid),
        }
    }

    fn open_stream(&self) -> Option<StreamHandle> {
        self.life
            .current_stream()
            .filter(|_| self.life.accepting.load(Ordering::Acquire))
    }

    /// Whether core lost the program and the pane waits for its new shell.
    pub(crate) fn is_lost(&self) -> bool {
        self.life.is_lost()
    }

    /// Refuses input up front while the pane waits for a new shell.
    pub(crate) fn validate_input(&self) -> io::Result<()> {
        if self.is_lost() && !self.life.ended() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                LOST_INPUT_MESSAGE,
            ));
        }
        Ok(())
    }

    pub(crate) fn try_write_user_input(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        let Some(stream) = self.open_stream() else {
            return Err(mpsc::error::TrySendError::Closed(bytes));
        };
        match stream.send_data(&bytes) {
            Ok(()) => Ok(()),
            Err(_) => Err(mpsc::error::TrySendError::Closed(bytes)),
        }
    }

    pub(crate) fn queue_user_input_submission(
        &self,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
    ) -> io::Result<std_mpsc::Receiver<io::Result<()>>> {
        self.validate_input()?;
        let stream = self
            .open_stream()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "core terminal closed"))?;
        let (reply_tx, reply_rx) = std_mpsc::channel();
        crate::thread_spawn::spawn_named("herdr-core-submit", move || {
            let result = stream.send_data(&text).and_then(|()| {
                std::thread::sleep(delay);
                stream.send_data(&enter)
            });
            let _ = reply_tx.send(result);
        })?;
        Ok(reply_rx)
    }

    pub(crate) fn write_terminal_response(&self, response: impl FnOnce() -> Option<Bytes>) {
        let Some(bytes) = response().filter(|bytes| !bytes.is_empty()) else {
            return;
        };
        if let Some(stream) = self.life.current_stream() {
            let _ = stream.send_automatic_input(&bytes);
        }
    }

    pub(crate) fn resize(&self, rows: u16, cols: u16, terminal_responses: Vec<Bytes>) {
        *lock(&self.life.size) = (cols.max(1), rows.max(1));
        let Some(stream) = self.life.current_stream() else {
            return;
        };
        let _ = stream.resize(cols, rows);
        for response in terminal_responses {
            let _ = stream.send_automatic_input(&response);
        }
    }

    /// Ends the program and removes its record; the stream reports the exit.
    /// A detach-only pane just stops viewing: its program keeps running.
    pub(crate) fn shutdown(&self) {
        if self.life.detach_only {
            self.detach();
            return;
        }
        if !self.life.accepting.swap(false, Ordering::AcqRel) {
            // The program already ended; its exit report removes the record.
            return;
        }
        let life = Arc::clone(&self.life);
        PENDING_KILLS.begin();
        let spawned = crate::thread_spawn::spawn_named("herdr-core-kill", move || {
            life.connection
                .call_terminal("terminal.kill", &life.address);
            life.connection.call_terminal("terminal.rm", &life.address);
            PENDING_KILLS.end();
        });
        if let Err(err) = spawned {
            PENDING_KILLS.end();
            warn!(pane_id = self.life.pane_id, %err, "cannot kill core terminal");
        }
    }
}

impl CoreIoHandle {
    /// Stops viewing the terminal without killing or removing it; later shutdowns are no-ops.
    pub(crate) fn detach(&self) {
        let life = &self.life;
        let _transition = lock(&life.transition);
        life.accepting.store(false, Ordering::Release);
        // A newer generation makes the close core sends back stale.
        life.generation.fetch_add(1, Ordering::AcqRel);
        life.connection.unregister(life);
        if let Some(stream) = lock(&life.stream).take() {
            if let Err(err) = stream.detach() {
                debug!(pane_id = life.pane_id, %err, "cannot detach from core terminal");
            }
        }
        debug!(
            pane_id = life.pane_id,
            address = life.address,
            "detached from a core terminal; its program keeps running"
        );
    }
}

fn stream_handler(life: Arc<PaneLife>, generation: u64) -> StreamHandler {
    Box::new(move |stream, event| match event {
        StreamEvent::Data(bytes) => {
            let result = {
                let mut on_read = lock(&life.on_read);
                (*on_read)(bytes)
            };
            for response in result.terminal_responses {
                if let Err(err) = stream.send_automatic_input(&response) {
                    debug!(pane_id = life.pane_id, %err, "cannot answer terminal query");
                    break;
                }
            }
        }
        StreamEvent::Closed(reason) => {
            if life.stale(generation) {
                return;
            }
            match reason.get("reason").and_then(Value::as_str) {
                Some(CONNECTION_LOST) => life.finish(exit_reason(&reason), false),
                Some(final_reason) if FINAL_CLOSE_REASONS.contains(&final_reason) => {
                    life.finish(exit_reason(&reason), true);
                }
                _ => life.confirm_close(generation, reason.clone()),
            }
        }
        StreamEvent::Resize { .. } | StreamEvent::SizeControl { .. } => {}
    })
}

/// Kill calls still in flight, so a stopping server can wait for them before it exits.
struct PendingKills {
    count: Mutex<usize>,
    idle: Condvar,
}

static PENDING_KILLS: PendingKills = PendingKills {
    count: Mutex::new(0),
    idle: Condvar::new(),
};

impl PendingKills {
    fn begin(&self) {
        *lock(&self.count) += 1;
    }

    fn end(&self) {
        let mut count = lock(&self.count);
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.idle.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut count = lock(&self.count);
        while *count > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            count = self
                .idle
                .wait_timeout(count, left)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
        true
    }
}

/// Waits for pane shutdowns that are still killing and removing their terminals.
pub(crate) fn wait_for_shutdowns() {
    if !PENDING_KILLS.wait(SHUTDOWN_TIMEOUT * 2) {
        warn!("herdr-core terminals still being stopped at exit");
    }
}

/// What a pane runtime attaches to: a terminal it just started, or one it re-adopts.
struct AttachPlan {
    pane_id: u32,
    rows: u16,
    cols: u16,
    address: String,
    key: String,
    initial_pid: Option<u32>,
    history: u64,
    adopted: bool,
    saved_pid: Option<u32>,
    detach_only: bool,
}

/// Runs the pane's program in a new core terminal and attaches to it.
/// `pid` receives the program's pid now and whenever core restarts it.
pub(crate) fn spawn(
    pane_id: u32,
    rows: u16,
    cols: u16,
    request: RunRequest,
    pid: Arc<AtomicU32>,
    on_read: ReadCallback,
    on_lifecycle: LifecycleCallback,
) -> io::Result<CoreTerminal> {
    let connection = connection()?;
    let (cols, rows) = (cols.max(1), rows.max(1));
    let key = new_terminal_key();
    let mut run_params = json!({
        "argv": request.argv,
        "env": request.env,
        "size": {"cols": cols, "rows": rows},
        "no_parent": true,
        "no_notify": true,
        "keep": true,
        "labels": {SESSION_LABEL: session_label(), TERMINAL_LABEL: key},
    });
    if let Some(cwd) = request.cwd {
        run_params["cwd"] = Value::String(cwd);
    }
    let terminal = connection.client.call("terminal.run", run_params)?;
    let address = terminal
        .get("address")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("core terminal.run returned no address"))?
        .to_owned();
    let plan = AttachPlan {
        pane_id,
        rows,
        cols,
        address,
        key,
        initial_pid: pid_of(&terminal),
        history: 0,
        adopted: false,
        saved_pid: None,
        detach_only: false,
    };
    attach(&connection, plan, pid, on_read, on_lifecycle)
}

/// Attaches to a live terminal a previous server left running, showing its screen and history.
/// A terminal core lost meanwhile is adopted waiting for its new shell.
pub(crate) fn adopt(
    pane_id: u32,
    rows: u16,
    cols: u16,
    terminal: &SessionTerminal,
    pid: Arc<AtomicU32>,
    on_read: ReadCallback,
    on_lifecycle: LifecycleCallback,
) -> io::Result<CoreTerminal> {
    let connection = connection()?;
    let plan = AttachPlan {
        pane_id,
        rows: rows.max(1),
        cols: cols.max(1),
        address: terminal.address.clone(),
        key: terminal.key.clone(),
        initial_pid: terminal.pid,
        history: ADOPT_HISTORY_LINES,
        adopted: true,
        saved_pid: terminal.saved_pid,
        detach_only: terminal.detach_only,
    };
    attach(&connection, plan, pid, on_read, on_lifecycle)
}

fn attach(
    connection: &Arc<Connection>,
    plan: AttachPlan,
    pid: Arc<AtomicU32>,
    on_read: ReadCallback,
    on_lifecycle: LifecycleCallback,
) -> io::Result<CoreTerminal> {
    let AttachPlan {
        pane_id,
        rows,
        cols,
        address,
        key,
        initial_pid,
        history,
        adopted,
        saved_pid,
        detach_only,
    } = plan;
    let (exit_tx, exit_rx) = oneshot::channel();
    let life = Arc::new(PaneLife {
        pane_id,
        address: address.clone(),
        key,
        connection: Arc::clone(connection),
        pid,
        accepting: AtomicBool::new(true),
        exit: Mutex::new(Some(exit_tx)),
        stream: Mutex::new(None),
        generation: AtomicU64::new(0),
        lost: AtomicBool::new(false),
        transition: Mutex::new(()),
        size: Mutex::new((cols, rows)),
        on_read: Arc::new(Mutex::new(on_read)),
        on_lifecycle,
        detach_only,
    });
    life.set_pid(initial_pid);

    let mut attach_params = json!({"terminal": address, "cols": cols, "rows": rows});
    if history > 0 {
        attach_params["history"] = json!(history);
    }
    // Registered first so a `lost` or `restarted` during the attach reaches this pane; the
    // transition lock holds those back until the attach outcome is recorded.
    let transition = lock(&life.transition);
    connection.register(&life);
    let attach = connection
        .client
        .attach(attach_params, stream_handler(Arc::clone(&life), 0));
    let attached = match attach {
        Ok((reply, stream)) => {
            let pid = reply.get("terminal").and_then(pid_of);
            if adopted && pid.is_some() {
                life.set_pid(pid);
            }
            *lock(&life.stream) = Some(stream);
            // Decided from the attach reply: core may have restarted it since it was listed.
            if adopted && restarted_since_save(saved_pid, pid) {
                announce_restart(&life);
            }
            true
        }
        // Core lost this program while no server was attached; its new shell comes later.
        Err(attach_err) if adopted && error_kind(&attach_err) == Some("unavailable") => {
            debug!(pane_id, address, %attach_err, "adopting a lost core terminal");
            life.lost.store(true, Ordering::Release);
            life.set_pid(None);
            false
        }
        // A re-adopted terminal that cannot be attached is left for the caller to replace.
        Err(attach_err) if adopted => {
            connection.unregister(&life);
            return Err(attach_err);
        }
        Err(attach_err) => {
            // A program that exits at once leaves no stream; show what it printed.
            let read = connection
                .client
                .call(
                    "terminal.read",
                    json!({"terminal": address, "lines": EARLY_EXIT_READ_LINES}),
                )
                .map_err(|_| {
                    connection.unregister(&life);
                    attach_err
                })?;
            if let Some(text) = read.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    let mut on_read = lock(&life.on_read);
                    let _ = (*on_read)(format!("{}\r\n", text.replace('\n', "\r\n")).as_bytes());
                }
            }
            connection.call_terminal("terminal.rm", &address);
            life.finish(ChildExitReason::Exited, false);
            false
        }
    };
    drop(transition);

    let pid = match life.pid.load(Ordering::Acquire) {
        0 => None,
        pid => Some(pid),
    };
    debug!(
        pane_id,
        address,
        key = life.key,
        ?pid,
        adopted,
        session = connection.target.session,
        attached,
        lost = life.is_lost(),
        "pane running on herdr-core"
    );
    Ok(CoreTerminal {
        handle: CoreIoHandle { life },
        pid,
        exit: exit_rx,
    })
}

/// Reports a restart found at adoption from a thread: the caller may be inside the async runtime.
fn announce_restart(life: &Arc<PaneLife>) {
    let pane = Arc::clone(life);
    let spawned = crate::thread_spawn::spawn_named("herdr-core-restarted", move || {
        let pid = pane.pid.load(Ordering::Acquire);
        (pane.on_lifecycle)(CoreLifecycle::Restarted {
            pid: (pid != 0).then_some(pid),
        });
    });
    if let Err(err) = spawned {
        warn!(pane_id = life.pane_id, %err, "cannot report a restarted core terminal");
    }
}

/// A core terminal labelled for this herdr session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionTerminal {
    pub address: String,
    pub key: String,
    pub pid: Option<u32>,
    pub live: bool,
    /// The program pid its pane saved, 0 when core had lost it then.
    pub saved_pid: Option<u32>,
    /// Owned by another client (herdr-app): viewed, never killed or removed.
    pub detach_only: bool,
}

impl SessionTerminal {
    /// A live terminal herdr-app placed in its layout, attached to by address.
    pub(crate) fn mirrored(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            key: String::new(),
            pid: None,
            live: true,
            saved_pid: None,
            detach_only: true,
        }
    }

    pub(crate) fn with_key(mut self, key: &str) -> Self {
        self.key = key.to_owned();
        self
    }

    pub(crate) fn with_saved_pid(mut self, saved_pid: Option<u32>) -> Self {
        self.saved_pid = saved_pid;
        self
    }
}

/// Whether a re-adopted terminal runs a fresh shell core started after its pane was saved.
/// No saved pid (an older session file) means unknown, which never resumes.
fn restarted_since_save(saved: Option<u32>, current: Option<u32>) -> bool {
    matches!((saved, current), (Some(saved), Some(current)) if saved != current)
}

/// Every terminal, live or finished, that carries this herdr session's label.
pub(crate) fn session_terminals() -> io::Result<Vec<SessionTerminal>> {
    let connection = connection()?;
    let session = session_label();
    let listed = connection.client.call(
        "terminal.list",
        json!({"all": true, "labels": {SESSION_LABEL: session}}),
    )?;
    let terminals = listed
        .get("terminals")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(terminals
        .iter()
        .filter(|terminal| label(terminal, SESSION_LABEL) == Some(session.as_str()))
        .filter_map(|terminal| {
            Some(SessionTerminal {
                address: terminal.get("address")?.as_str()?.to_owned(),
                key: label(terminal, TERMINAL_LABEL)
                    .unwrap_or_default()
                    .to_owned(),
                pid: pid_of(terminal),
                live: terminal.get("state").and_then(Value::as_str) != Some("finished"),
                saved_pid: None,
                detach_only: false,
            })
        })
        .collect())
}

/// Addresses of every terminal core has not finished, whoever started it.
pub(crate) fn live_addresses() -> io::Result<HashSet<String>> {
    let connection = connection()?;
    let listed = connection.client.call("terminal.list", json!({}))?;
    Ok(listed
        .get("terminals")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|terminal| terminal.get("state").and_then(Value::as_str) != Some("finished"))
        .filter_map(|terminal| Some(terminal.get("address")?.as_str()?.to_owned()))
        .collect())
}

fn label<'a>(terminal: &'a Value, key: &str) -> Option<&'a str> {
    terminal.get("labels")?.get(key)?.as_str()
}

/// What `remove_finished_records` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FinishedCleanup {
    pub removed: usize,
    /// Live terminals of this session that no pane claimed; they keep running.
    pub unclaimed_live: usize,
}

/// Removes this session's finished records and counts its live terminals that no pane claimed.
pub(crate) fn remove_finished_records(claimed: &HashSet<String>) -> io::Result<FinishedCleanup> {
    let terminals = session_terminals()?;
    let connection = connection()?;
    let mut cleanup = FinishedCleanup::default();
    for terminal in terminals {
        if terminal.live {
            if !claimed.contains(&terminal.key) {
                cleanup.unclaimed_live += 1;
            }
            continue;
        }
        connection.call_terminal("terminal.rm", &terminal.address);
        debug!(
            address = terminal.address,
            key = terminal.key,
            "removed finished herdr-core terminal record"
        );
        cleanup.removed += 1;
    }
    Ok(cleanup)
}

/// What woke a document reader.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DocWake {
    pub dirty: bool,
    /// A new core connection: the document must be read again even at the same version.
    pub reconnected: bool,
}

/// Wakes the reader of one core document when it may have changed.
pub(crate) struct DocWatch {
    name: String,
    state: Mutex<DocWake>,
    wake: Condvar,
}

static DOC_WATCH: Mutex<Option<Arc<DocWatch>>> = Mutex::new(None);

/// Starts routing the local core's events for document `name` to the returned watch.
pub(crate) fn watch_doc(name: &str) -> Arc<DocWatch> {
    let watch = Arc::new(DocWatch {
        name: name.to_owned(),
        state: Mutex::new(DocWake {
            dirty: true,
            reconnected: false,
        }),
        wake: Condvar::new(),
    });
    *lock(&DOC_WATCH) = Some(Arc::clone(&watch));
    watch
}

fn doc_watch() -> Option<Arc<DocWatch>> {
    lock(&DOC_WATCH).clone()
}

/// Doc events name the document; other machines' documents carry `machine` and are ignored.
fn on_doc_event(event: &Value) {
    let Some(watch) = doc_watch() else {
        return;
    };
    let data = event.get("data").unwrap_or(&Value::Null);
    let remote = event.get("machine").or_else(|| data.get("machine"));
    if remote.is_some_and(|machine| !machine.is_null()) {
        return;
    }
    if data.get("name").and_then(Value::as_str) == Some(watch.name.as_str()) {
        watch.mark(false);
    }
}

impl DocWatch {
    fn mark(&self, reconnected: bool) {
        let mut state = lock(&self.state);
        state.dirty = true;
        state.reconnected |= reconnected;
        self.wake.notify_all();
    }

    /// Waits up to `timeout` for a change and takes what woke it.
    pub(crate) fn wait(&self, timeout: Duration) -> DocWake {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.state);
        while !state.dirty {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self
                .wake
                .wait_timeout(state, left)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
        std::mem::take(&mut *state)
    }

    /// Asks for another read, as after a failed one.
    pub(crate) fn retry(&self, reconnected: bool) {
        self.mark(reconnected);
    }
}

/// Wakes the reader of the core's terminal list when a terminal may have changed.
pub(crate) struct TerminalWatch {
    dirty: Mutex<bool>,
    wake: Condvar,
}

static TERMINAL_WATCH: Mutex<Option<Arc<TerminalWatch>>> = Mutex::new(None);

/// Starts routing the local core's terminal events to the returned watch.
pub(crate) fn watch_terminals() -> Arc<TerminalWatch> {
    let watch = Arc::new(TerminalWatch {
        dirty: Mutex::new(true),
        wake: Condvar::new(),
    });
    *lock(&TERMINAL_WATCH) = Some(Arc::clone(&watch));
    watch
}

fn mark_terminals_changed() {
    if let Some(watch) = lock(&TERMINAL_WATCH).clone() {
        *lock(&watch.dirty) = true;
        watch.wake.notify_all();
    }
}

impl TerminalWatch {
    /// Waits up to `timeout` for a change; returns whether one came.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut dirty = lock(&self.dirty);
        while !*dirty {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            dirty = self
                .wake
                .wait_timeout(dirty, left)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
        std::mem::take(&mut *dirty)
    }
}

/// The local core's live terminals, each as core describes it.
pub(crate) fn list_live_terminals() -> io::Result<Vec<Value>> {
    let connection = connection()?;
    let listed = connection.client.call("terminal.list", json!({}))?;
    Ok(listed
        .get("terminals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Addresses this server is attached to now, as panes or popups.
pub(crate) fn attached_addresses() -> HashSet<String> {
    lock(&CONNECTION)
        .as_ref()
        .map(|connection| lock(&connection.panes).keys().cloned().collect())
        .unwrap_or_default()
}

/// The `herdr.session` label this server gives its terminals.
pub(crate) fn own_session_label() -> String {
    session_label()
}

/// Reads a document of the local core: its value (null when unwritten) and version.
pub(crate) fn doc_get(name: &str) -> io::Result<(Value, u64)> {
    let connection = connection()?;
    let reply = connection.client.call("doc.get", json!({"name": name}))?;
    let version = reply.get("version").and_then(Value::as_u64).unwrap_or(0);
    Ok((reply.get("value").cloned().unwrap_or(Value::Null), version))
}

/// Writes a document if it is still at `version`; a stale write fails with kind `conflict`.
pub(crate) fn doc_set(name: &str, value: &Value, version: u64) -> io::Result<u64> {
    let connection = connection()?;
    let reply = connection.client.call(
        "doc.set",
        json!({"name": name, "value": value, "version": version}),
    )?;
    reply
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| io::Error::other("core doc.set returned no version"))
}

/// The herdr-app labels of a terminal started for a shared pane (`app:src/window.rs:2966-2971`),
/// so herdr-app adopts it if this server dies before the layout names it.
pub(crate) struct SharedPlacement<'a> {
    pub space: &'a str,
    pub tab: &'a str,
    /// The `herdr.terminal` key the pane saves to find this terminal again.
    pub key: &'a str,
}

/// Starts a kept terminal for a shared pane without attaching to it; returns its address.
pub(crate) fn run_shared_terminal(
    request: RunRequest,
    rows: u16,
    cols: u16,
    placement: SharedPlacement<'_>,
) -> io::Result<String> {
    let connection = connection()?;
    let mut run_params = json!({
        "argv": request.argv,
        "env": request.env,
        "size": {"cols": cols.max(1), "rows": rows.max(1)},
        "no_parent": true,
        "no_notify": true,
        "keep": true,
        "labels": {
            SESSION_LABEL: session_label(),
            TERMINAL_LABEL: placement.key,
            "herdr.space": placement.space,
            "herdr.tab": placement.tab,
            "herdr.seen": "0",
        },
    });
    if let Some(cwd) = request.cwd {
        run_params["cwd"] = Value::String(cwd);
    }
    let terminal = connection.client.call("terminal.run", run_params)?;
    terminal
        .get("address")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("core terminal.run returned no address"))
}

/// Gives a terminal herdr-app's placement labels and this session's labels, keeping its key.
pub(crate) fn label_shared_terminal(
    address: &str,
    key: &str,
    placement: SharedPlacement<'_>,
) -> io::Result<()> {
    let connection = connection()?;
    let mut labels = json!({
        SESSION_LABEL: session_label(),
        "herdr.space": placement.space,
        "herdr.tab": placement.tab,
    });
    if !key.is_empty() {
        labels[TERMINAL_LABEL] = Value::String(key.to_owned());
    }
    connection.client.call(
        "terminal.label",
        json!({"terminal": address, "labels": labels}),
    )?;
    Ok(())
}

/// Labels a terminal placed from the unplaced list with herdr-app's space and tab only.
pub(crate) fn label_placement(address: &str, space: &str, tab: &str) -> io::Result<()> {
    let connection = connection()?;
    connection.client.call(
        "terminal.label",
        json!({"terminal": address, "labels": {"herdr.space": space, "herdr.tab": tab}}),
    )?;
    Ok(())
}

/// Ends a terminal and removes its record, waiting for both calls.
pub(crate) fn kill_terminal(address: &str) -> io::Result<()> {
    let connection = connection()?;
    connection.call_terminal("terminal.kill", address);
    connection.call_terminal("terminal.rm", address);
    Ok(())
}

/// Ends a terminal and removes its record on a thread a stopping server waits for.
pub(crate) fn kill_terminal_later(address: String) {
    PENDING_KILLS.begin();
    let spawned = crate::thread_spawn::spawn_named("herdr-core-kill", move || {
        if let Err(err) = kill_terminal(&address) {
            warn!(address, %err, "cannot end a shared herdr-core terminal");
        }
        PENDING_KILLS.end();
    });
    if let Err(err) = spawned {
        PENDING_KILLS.end();
        warn!(%err, "cannot end a shared herdr-core terminal");
    }
}

/// One call on this server's core connection.
pub(crate) fn call(method: &str, params: Value) -> io::Result<Value> {
    connection()?.client.call(method, params)
}

/// Whether there is no open core connection, so the next call reconnects.
pub(crate) fn connection_is_down() -> bool {
    lock(&CONNECTION)
        .as_ref()
        .is_none_or(|connection| connection.client.is_closed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(15);
    // The connection is process-wide and one test deliberately breaks it.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn the_environment_overrides_the_config_either_way() {
        let on = Some(OsStr::new("1"));
        let off = Some(OsStr::new("0"));
        assert!(!backend_requested(None, false));
        assert!(backend_requested(None, true));
        assert!(backend_requested(on, false));
        assert!(!backend_requested(off, true));
        // Only 1 and 0 override; anything else leaves the config in charge.
        assert!(backend_requested(Some(OsStr::new("yes")), true));
        assert!(!backend_requested(Some(OsStr::new("")), false));
    }

    #[test]
    fn a_herdr_session_maps_to_the_core_session_of_the_same_name() {
        assert_eq!(core_session(false, None, None, false), "default");
        assert_eq!(core_session(false, None, Some("work"), false), "work");
    }

    #[test]
    fn debug_builds_map_to_dev_core_sessions() {
        assert_eq!(core_session(false, None, None, true), "default-dev");
        assert_eq!(core_session(false, None, Some("work"), true), "work-dev");
    }

    #[test]
    fn an_explicit_core_session_wins_over_the_mapping_but_not_isolation() {
        let explicit = || Some("scratch".to_owned());
        assert_eq!(
            core_session(false, explicit(), Some("work"), true),
            "scratch"
        );
        assert_eq!(core_session(false, explicit(), None, false), "scratch");
        assert_eq!(
            core_session(false, Some(String::new()), None, false),
            "default"
        );
        assert_eq!(
            core_session(true, explicit(), Some("work"), true),
            ISOLATED_SESSION
        );
        assert_eq!(core_session(true, None, None, false), ISOLATED_SESSION);
    }

    #[test]
    fn hc_is_found_from_the_override_then_path_then_the_install_dir() {
        let root = std::env::temp_dir().join(format!("herdr-hc-resolve-{}", std::process::id()));
        let on_path = root.join("path");
        let home = root.join("home");
        let installed = home.join(INSTALL_DIR);
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        let make_executable = |dir: &Path| make_executable(dir, "hc");
        let path = || Some(on_path.clone().into_os_string());
        let empty_path = || Some(root.join("empty").into_os_string());

        assert_eq!(resolve_bin(None, path(), Some(home.clone())), None);
        let installed_bin = make_executable(&installed);
        assert_eq!(
            resolve_bin(None, path(), Some(home.clone())),
            Some(installed_bin.clone())
        );
        let path_bin = make_executable(&on_path);
        assert_eq!(
            resolve_bin(None, path(), Some(home.clone())),
            Some(path_bin)
        );
        assert_eq!(
            resolve_bin(None, empty_path(), Some(home.clone())),
            Some(installed_bin)
        );
        // An explicit path is taken as given, so a wrong one is reported, not skipped.
        assert_eq!(
            resolve_bin(Some("/nowhere/hc".into()), path(), Some(home.clone())),
            Some(PathBuf::from("/nowhere/hc"))
        );
        std::fs::write(on_path.join("hc"), "").unwrap();
        std::fs::set_permissions(on_path.join("hc"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert_eq!(
            resolve_bin(None, path(), None),
            None,
            "a file that is not executable is not hc"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn herdr_core_anywhere_wins_over_hc_anywhere() {
        let root =
            std::env::temp_dir().join(format!("herdr-core-resolve-order-{}", std::process::id()));
        let on_path = root.join("path");
        let home = root.join("home");
        let installed = home.join(INSTALL_DIR);
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        let path = || Some(on_path.clone().into_os_string());

        let hc_on_path = make_executable(&on_path, "hc");
        assert_eq!(
            resolve_bin(None, path(), Some(home.clone())),
            Some(hc_on_path)
        );
        let installed_core = make_executable(&installed, "herdr-core");
        assert_eq!(
            resolve_bin(None, path(), Some(home.clone())),
            Some(installed_core),
            "another tool named hc earlier on PATH must not win over herdr-core"
        );
        let core_on_path = make_executable(&on_path, "herdr-core");
        assert_eq!(
            resolve_bin(None, path(), Some(home.clone())),
            Some(core_on_path)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn make_executable(dir: &Path, name: &str) -> PathBuf {
        let bin = dir.join(name);
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[test]
    fn share_layout_env_overrides_the_config_both_ways() {
        assert!(!share_layout_from(None, false));
        assert!(share_layout_from(None, true));
        assert!(share_layout_from(Some(OsStr::new("1")), false));
        assert!(!share_layout_from(Some(OsStr::new("0")), true));
        assert!(share_layout_from(Some(OsStr::new("yes")), true));
        assert!(!share_layout_from(Some(OsStr::new("")), false));
    }

    #[test]
    fn shared_layout_is_unknown_until_the_app_decides() {
        assert_eq!(shared_layout_from_state(SHARED_LAYOUT_UNDECIDED), None);
        assert_eq!(shared_layout_from_state(SHARED_LAYOUT_OFF), Some(false));
        assert_eq!(shared_layout_from_state(SHARED_LAYOUT_ON), Some(true));
    }

    struct Pane {
        terminal: CoreTerminal,
        output: std_mpsc::Receiver<Vec<u8>>,
        pid: Arc<AtomicU32>,
        lifecycle: std_mpsc::Receiver<CoreLifecycle>,
    }

    impl Pane {
        fn life(&self) -> &Arc<PaneLife> {
            &self.terminal.handle.life
        }

        fn wait_for_output(&self, needle: &str) {
            let deadline = Instant::now() + WAIT;
            let mut seen = Vec::new();
            while !String::from_utf8_lossy(&seen).contains(needle) {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.output.recv_timeout(left) {
                    Ok(bytes) => seen.extend(bytes),
                    Err(_) => panic!(
                        "no {needle:?} in core output: {:?}",
                        String::from_utf8_lossy(&seen)
                    ),
                }
            }
        }

        fn wait_for_exit(&mut self) -> ChildExitReason {
            let deadline = Instant::now() + WAIT;
            loop {
                match self.terminal.exit.try_recv() {
                    Ok(reason) => return reason,
                    Err(oneshot::error::TryRecvError::Empty) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(err) => panic!("no exit reported: {err:?}"),
                }
            }
        }

        fn next_lifecycle(&self) -> CoreLifecycle {
            self.lifecycle
                .recv_timeout(WAIT)
                .expect("a lifecycle report")
        }

        fn exit_reported_within(&mut self, wait: Duration) -> bool {
            std::thread::sleep(wait);
            !matches!(
                self.terminal.exit.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        }
    }

    fn run(script: &str) -> Pane {
        let (tx, output) = std_mpsc::channel();
        let on_read: ReadCallback = Box::new(move |bytes| {
            let _ = tx.send(bytes.to_vec());
            PtyReadResult {
                terminal_responses: Vec::new(),
            }
        });
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", script]);
        let pid = Arc::new(AtomicU32::new(0));
        let (lifecycle_tx, lifecycle) = std_mpsc::channel();
        let lifecycle_tx = Mutex::new(lifecycle_tx);
        let terminal = spawn(
            7,
            24,
            80,
            RunRequest::from_command(&cmd),
            Arc::clone(&pid),
            on_read,
            Box::new(move |report| {
                let _ = lock(&lifecycle_tx).send(report);
            }),
        )
        .expect("core terminal");
        Pane {
            terminal,
            output,
            pid,
            lifecycle,
        }
    }

    fn exists(connection: &Connection, address: &str) -> bool {
        match connection
            .client
            .call("terminal.get", json!({"terminal": address}))
        {
            Ok(_) => true,
            Err(err) if error_kind(&err) == Some("not_found") => false,
            Err(err) => panic!("terminal.get {address}: {err}"),
        }
    }

    fn wait_until_removed(connection: &Connection, address: &str) {
        let deadline = Instant::now() + WAIT;
        while exists(connection, address) {
            assert!(Instant::now() < deadline, "{address} was not removed");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn kill_and_remove(connection: &Connection, address: &str) {
        connection.call_terminal("terminal.kill", address);
        connection.call_terminal("terminal.rm", address);
    }

    #[test]
    fn a_live_pane_streams_output_refreshes_its_pid_and_is_removed_on_shutdown() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo core-ready; exec sleep 30");
        pane.wait_for_output("core-ready");
        let pid = pane.terminal.pid.expect("terminal.run reports a pid");
        assert_eq!(pane.terminal.handle.pid(), Some(pid));
        assert_eq!(pane.pid.load(Ordering::Acquire), pid);

        let life = Arc::clone(pane.life());
        let record = life
            .connection
            .client
            .call("terminal.get", json!({"terminal": life.address}))
            .expect("terminal record");
        assert_eq!(record["keep"], json!(true), "panes start kept");

        pane.terminal.handle.shutdown();
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Interrupted);
        wait_until_removed(&life.connection, &life.address);
        assert!(pane
            .terminal
            .handle
            .try_write_user_input(Bytes::from_static(b"x"))
            .is_err());
    }

    #[test]
    fn a_program_that_ends_reports_exited_once_and_is_removed() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo short-lived; sleep 0.3");
        pane.wait_for_output("short-lived");
        let life = Arc::clone(pane.life());
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Exited);
        wait_until_removed(&life.connection, &life.address);
        assert!(lock(&life.connection.panes).get(&life.address).is_none());
    }

    #[test]
    fn a_finished_event_ends_a_pane_whose_stream_stays_open() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo waiting; exec sleep 30");
        pane.wait_for_output("waiting");
        let life = Arc::clone(pane.life());
        let finished = json!({"type": "finished", "terminal": life.address,
                              "data": {"reason": "exited", "exit_code": 0}});
        life.connection.on_event(&finished);
        assert!(
            !pane.exit_reported_within(EVENT_EXIT_GRACE / 2),
            "the stream's own close gets a grace period"
        );
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Exited);
        kill_and_remove(&life.connection, &life.address);
    }

    #[test]
    fn a_lost_connection_ends_its_panes_and_the_next_spawn_reconnects() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo before-loss; exec sleep 30");
        pane.wait_for_output("before-loss");
        let lost = Arc::clone(&pane.life().connection);
        let address = pane.life().address.clone();
        let _ = lock(&lost.child).kill();
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Interrupted);

        let mut next = run("echo after-loss; exec sleep 30");
        next.wait_for_output("after-loss");
        let fresh = Arc::clone(&next.life().connection);
        assert!(!Arc::ptr_eq(&lost, &fresh));
        assert!(
            exists(&fresh, &address),
            "losing the connection keeps programs"
        );
        kill_and_remove(&fresh, &address);
        next.terminal.handle.shutdown();
        assert_eq!(next.wait_for_exit(), ChildExitReason::Interrupted);
        wait_until_removed(&fresh, &next.life().address);
    }

    #[test]
    fn a_restart_counts_only_with_a_saved_pid_that_differs_from_the_current_one() {
        assert!(!restarted_since_save(None, Some(20)), "older session file");
        assert!(!restarted_since_save(Some(20), Some(20)), "never stopped");
        assert!(
            !restarted_since_save(Some(20), None),
            "still waiting for a shell"
        );
        assert!(restarted_since_save(Some(20), Some(30)));
        assert!(restarted_since_save(Some(0), Some(30)), "lost when saved");
    }

    #[test]
    fn lost_and_restarted_events_refuse_input_then_reattach_to_the_new_shell() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo kept-ready; exec cat");
        pane.wait_for_output("kept-ready");
        let pid = pane.terminal.pid.expect("pid");
        let life = Arc::clone(pane.life());

        life.connection
            .on_event(&json!({"type": "lost", "terminal": life.address, "data": {}}));
        assert_eq!(pane.next_lifecycle(), CoreLifecycle::Lost);
        assert_eq!(pane.terminal.handle.pid(), None);
        assert!(pane.terminal.handle.is_lost());
        assert!(pane
            .terminal
            .handle
            .try_write_user_input(Bytes::from_static(b"x"))
            .is_err());
        let refused = pane.terminal.handle.validate_input().expect_err("refused");
        assert_eq!(refused.to_string(), LOST_INPUT_MESSAGE);
        assert!(!pane.exit_reported_within(Duration::from_millis(100)));

        // The program never really went away, so the reattach finds the same one.
        life.connection.on_event(
            &json!({"type": "restarted", "terminal": life.address, "data": {"pid": 4242}}),
        );
        assert_eq!(
            pane.next_lifecycle(),
            CoreLifecycle::Restarted { pid: Some(pid) }
        );
        assert!(!pane.terminal.handle.is_lost());
        assert_eq!(pane.pid.load(Ordering::Acquire), pid);
        pane.terminal
            .handle
            .try_write_user_input(Bytes::from_static(b"after-restart\n"))
            .expect("input reaches the reattached stream");
        pane.wait_for_output("after-restart");

        pane.terminal.handle.shutdown();
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Interrupted);
        wait_until_removed(&life.connection, &life.address);
    }

    #[test]
    fn a_program_killed_by_a_signal_is_lost_and_comes_back_as_a_new_shell() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo doomed; exec sleep 300");
        pane.wait_for_output("doomed");
        let pid = pane.terminal.pid.expect("pid");
        let life = Arc::clone(pane.life());
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        assert_eq!(pane.next_lifecycle(), CoreLifecycle::Lost);
        let CoreLifecycle::Restarted { pid: Some(new_pid) } = pane.next_lifecycle() else {
            panic!("restarted without a pid");
        };
        assert_ne!(new_pid, pid);
        assert_eq!(pane.terminal.handle.pid(), Some(new_pid));
        pane.terminal
            .handle
            .try_write_user_input(Bytes::from_static(b"echo new-shell-$((6*7))\n"))
            .expect("input reaches the new shell");
        pane.wait_for_output("new-shell-42");
        assert!(!pane.exit_reported_within(Duration::from_millis(100)));

        pane.terminal.handle.shutdown();
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Interrupted);
        wait_until_removed(&life.connection, &life.address);
    }

    #[test]
    fn a_kept_program_that_exits_with_a_code_still_ends_the_pane() {
        if !enabled() {
            return;
        }
        let _serial = lock(&SERIAL);
        let mut pane = run("echo leaving; sleep 0.3; exit 3");
        pane.wait_for_output("leaving");
        let life = Arc::clone(pane.life());
        assert_eq!(pane.wait_for_exit(), ChildExitReason::Exited);
        wait_until_removed(&life.connection, &life.address);
        assert!(pane.lifecycle.try_recv().is_err(), "no loss for an exit");
    }
}
