//! Spike: run a pane's program in a herdr-core terminal instead of a local PTY.
//!
//! One `hc connect` child per pane carries the framed protocol. The pane's
//! existing read callback consumes the attach stream exactly as it consumes
//! PTY output.

use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc, Arc, Mutex,
    },
    time::Duration,
};

use bytes::Bytes;
use portable_pty::CommandBuilder;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::platform::ChildExitReason;
use crate::pty::actor::PtyReadResult;

pub(crate) const BACKEND_ENV_VAR: &str = "HERDR_CORE_BACKEND";
pub(crate) const SESSION_ENV_VAR: &str = "HERDR_CORE_SESSION";
/// Path to the `hc` binary, for callers whose PATH does not carry it.
pub(crate) const BIN_ENV_VAR: &str = "HERDR_CORE_BIN";
/// Test support: give each `XDG_RUNTIME_DIR` its own core state, so isolated
/// test servers do not contend for one session's state directory.
pub(crate) const ISOLATE_ENV_VAR: &str = "HERDR_CORE_STATE_FROM_RUNTIME_DIR";
// Never the user's `default` core unless they name it.
const DEFAULT_SESSION: &str = "herdr-spike";
const ISOLATED_SESSION: &str = "t";

const FRAME_HEADER: usize = 9;
const MAX_PAYLOAD: usize = 16 << 20;
const KIND_DATA: u8 = 0;
const KIND_CREDIT: u8 = 1;
const KIND_CLOSE: u8 = 2;
const KIND_RESIZE: u8 = 3;
const KIND_AUTOMATIC_INPUT: u8 = 6;

const KILL_REQUEST_ID: u64 = 10;
const REMOVE_REQUEST_ID: u64 = 11;
/// Channel value for a pane whose program ended before a stream could open.
const NO_STREAM: u32 = u32::MAX;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

type ReadCallback = Box<dyn FnMut(&[u8]) -> PtyReadResult + Send + 'static>;

pub(crate) fn enabled() -> bool {
    std::env::var_os(BACKEND_ENV_VAR).is_some_and(|value| value == "1")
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

pub(crate) struct CoreTerminal {
    pub handle: CoreIoHandle,
    pub pid: Option<u32>,
    pub exit: oneshot::Receiver<ChildExitReason>,
}

struct Shared {
    writer: Mutex<ChildStdin>,
    child: Mutex<Child>,
    channel: u32,
    address: String,
    automatic_input: bool,
    accepting: AtomicBool,
    pid: Option<u32>,
}

impl Shared {
    fn send(&self, channel: u32, kind: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut frame = Vec::with_capacity(FRAME_HEADER + payload.len());
        frame.extend_from_slice(&channel.to_le_bytes());
        frame.push(kind);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writer.write_all(&frame)?;
        writer.flush()
    }

    fn request(&self, id: u64, method: &str) -> std::io::Result<()> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": {"terminal": self.address},
        });
        let body = serde_json::to_vec(&request).map_err(std::io::Error::other)?;
        self.send(0, KIND_DATA, &body)
    }

    fn end_connection(&self) {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }

    fn send_response(&self, bytes: &[u8]) -> std::io::Result<()> {
        let kind = if self.automatic_input {
            KIND_AUTOMATIC_INPUT
        } else {
            KIND_DATA
        };
        self.send(self.channel, kind, bytes)
    }
}

#[derive(Clone)]
pub(crate) struct CoreIoHandle {
    shared: Arc<Shared>,
}

impl CoreIoHandle {
    /// The program's pid on this machine, as `terminal.run` reported it.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.shared.pid
    }

    pub(crate) fn try_write_user_input(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(mpsc::error::TrySendError::Closed(bytes));
        }
        match self.shared.send(self.shared.channel, KIND_DATA, &bytes) {
            Ok(()) => Ok(()),
            Err(_) => Err(mpsc::error::TrySendError::Closed(bytes)),
        }
    }

    pub(crate) fn queue_user_input_submission(
        &self,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
    ) -> std::io::Result<std_mpsc::Receiver<std::io::Result<()>>> {
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "core terminal closed",
            ));
        }
        let (reply_tx, reply_rx) = std_mpsc::channel();
        let shared = Arc::clone(&self.shared);
        crate::thread_spawn::spawn_named("herdr-core-submit", move || {
            let result = shared
                .send(shared.channel, KIND_DATA, &text)
                .and_then(|()| {
                    std::thread::sleep(delay);
                    shared.send(shared.channel, KIND_DATA, &enter)
                });
            let _ = reply_tx.send(result);
        })?;
        Ok(reply_rx)
    }

    pub(crate) fn write_terminal_response(&self, response: impl FnOnce() -> Option<Bytes>) {
        if let Some(bytes) = response().filter(|bytes| !bytes.is_empty()) {
            let _ = self.shared.send_response(&bytes);
        }
    }

    pub(crate) fn resize(&self, rows: u16, cols: u16, terminal_responses: Vec<Bytes>) {
        let mut payload = [0u8; 4];
        payload[..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..].copy_from_slice(&rows.to_le_bytes());
        let _ = self.shared.send(self.shared.channel, KIND_RESIZE, &payload);
        for response in terminal_responses {
            let _ = self.shared.send_response(&response);
        }
    }

    /// Ends the program and removes its record; the reader thread finishes the exchange.
    pub(crate) fn shutdown(&self) {
        if !self.shared.accepting.swap(false, Ordering::AcqRel) {
            // The program already ended; the reader removes the record itself.
            return;
        }
        if self
            .shared
            .request(KILL_REQUEST_ID, "terminal.kill")
            .is_err()
        {
            self.shared.end_connection();
            return;
        }
        // A core that never answers must not leave the connection open forever.
        let shared = Arc::clone(&self.shared);
        let _ = crate::thread_spawn::spawn_named("herdr-core-reap", move || {
            std::thread::sleep(SHUTDOWN_GRACE);
            shared.end_connection();
        });
    }
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<Option<(u32, u8, Vec<u8>)>> {
    let mut header = [0u8; FRAME_HEADER];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let channel = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let kind = header[4];
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(std::io::Error::other(format!(
            "core frame of {len} bytes exceeds {MAX_PAYLOAD}"
        )));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some((channel, kind, payload)))
}

fn rpc_result(message: Value, method: &str) -> std::io::Result<Value> {
    if let Some(error) = message.get("error") {
        return Err(std::io::Error::other(format!(
            "core {method} failed: {error}"
        )));
    }
    message
        .get("result")
        .cloned()
        .ok_or_else(|| std::io::Error::other(format!("core {method} returned no result")))
}

/// Sends one request on channel 0 and reads frames until its reply arrives.
fn call_framed(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
) -> std::io::Result<Value> {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let body = serde_json::to_vec(&request).map_err(std::io::Error::other)?;
    let mut frame = Vec::with_capacity(FRAME_HEADER + body.len());
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame.push(KIND_DATA);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    stdin.write_all(&frame)?;
    stdin.flush()?;
    loop {
        let Some((channel, kind, payload)) = read_frame(stdout)? else {
            return Err(std::io::Error::other(format!(
                "core closed the connection during {method}"
            )));
        };
        if channel != 0 || kind != KIND_DATA {
            continue;
        }
        let message: Value = serde_json::from_slice(&payload).map_err(std::io::Error::other)?;
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            return rpc_result(message, method);
        }
    }
}

fn exit_reason_from_close(payload: &[u8]) -> ChildExitReason {
    let reason = serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match reason.as_deref() {
        Some("exited") => ChildExitReason::Exited,
        Some(_) => ChildExitReason::Interrupted,
        None => ChildExitReason::WaitFailed,
    }
}

pub(crate) fn spawn(
    pane_id: u32,
    rows: u16,
    cols: u16,
    request: RunRequest,
    mut on_read: ReadCallback,
) -> std::io::Result<CoreTerminal> {
    let bin = std::env::var_os(BIN_ENV_VAR).unwrap_or_else(|| "hc".into());
    let isolated_state = std::env::var_os(ISOLATE_ENV_VAR)
        .is_some_and(|value| value == "1")
        .then(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .flatten()
        .map(|runtime_dir| std::path::Path::new(&runtime_dir).join("hc-state"));
    let session = std::env::var(SESSION_ENV_VAR).unwrap_or_else(|_| {
        // Core socket names include the session; deep test directories hit the OS path limit.
        if isolated_state.is_some() {
            ISOLATED_SESSION.to_owned()
        } else {
            DEFAULT_SESSION.to_owned()
        }
    });
    let mut command = Command::new(&bin);
    command.args(["connect", "--session", &session]);
    if let Some(state_home) = isolated_state {
        command.env("XDG_STATE_HOME", state_home);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("cannot start herdr-core ({}): {err}", bin.to_string_lossy()),
            )
        })?;
    let stderr = child.stderr.take();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("hc connect has no stdin"))?;
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("hc connect has no stdout"))?,
    );

    let hello = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {"generation": 1, "framed": true},
    });
    stdin.write_all(format!("{hello}\n").as_bytes())?;
    stdin.flush()?;
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    if line.trim().is_empty() {
        // hc explains a failed connection on stderr and closes stdout.
        let mut reason = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut reason);
        }
        let _ = child.wait();
        return Err(std::io::Error::other(format!(
            "herdr-core did not answer: {}",
            reason.trim()
        )));
    }
    let hello: Value = serde_json::from_str(&line).map_err(std::io::Error::other)?;
    rpc_result(hello, "hello")?;
    // Nothing reads stderr after the handshake; an open pipe could fill and stall hc.
    drop(stderr);

    let mut run_params = json!({
        "argv": request.argv,
        "env": request.env,
        "size": {"cols": cols.max(1), "rows": rows.max(1)},
        "no_parent": true,
        "no_notify": true,
        "labels": {"herdr.pane": pane_id.to_string()},
    });
    if let Some(cwd) = request.cwd {
        run_params["cwd"] = Value::String(cwd);
    }
    let terminal = call_framed(&mut stdin, &mut stdout, 2, "terminal.run", run_params)?;
    let address = terminal
        .get("address")
        .and_then(Value::as_str)
        .ok_or_else(|| std::io::Error::other("core terminal.run returned no address"))?
        .to_owned();
    let pid = terminal
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());

    let attach = call_framed(
        &mut stdin,
        &mut stdout,
        3,
        "terminal.attach",
        json!({"terminal": address, "cols": cols.max(1), "rows": rows.max(1)}),
    );
    let attach = match attach {
        Ok(attach) => attach,
        Err(attach_err) => {
            // A program that exits at once leaves no stream; show what it printed.
            let read = call_framed(
                &mut stdin,
                &mut stdout,
                4,
                "terminal.read",
                json!({"terminal": address, "lines": 1000}),
            )
            .map_err(|_| attach_err)?;
            if let Some(text) = read.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    let _ = on_read(format!("{}\r\n", text.replace('\n', "\r\n")).as_bytes());
                }
            }
            let _ = call_framed(
                &mut stdin,
                &mut stdout,
                REMOVE_REQUEST_ID,
                "terminal.rm",
                json!({"terminal": address}),
            );
            let shared = Arc::new(Shared {
                writer: Mutex::new(stdin),
                child: Mutex::new(child),
                channel: NO_STREAM,
                address,
                automatic_input: false,
                accepting: AtomicBool::new(false),
                pid,
            });
            shared.end_connection();
            let (exit_tx, exit_rx) = oneshot::channel();
            let _ = exit_tx.send(ChildExitReason::Exited);
            return Ok(CoreTerminal {
                handle: CoreIoHandle { shared },
                pid,
                exit: exit_rx,
            });
        }
    };
    let channel = attach
        .get("channel")
        .and_then(Value::as_u64)
        .and_then(|channel| u32::try_from(channel).ok())
        .ok_or_else(|| std::io::Error::other("core terminal.attach returned no channel"))?;
    let automatic_input = attach
        .get("automatic_input")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let shared = Arc::new(Shared {
        writer: Mutex::new(stdin),
        child: Mutex::new(child),
        channel,
        address: address.clone(),
        automatic_input,
        accepting: AtomicBool::new(true),
        pid,
    });
    let (exit_tx, exit_rx) = oneshot::channel();

    {
        let shared = Arc::clone(&shared);
        crate::thread_spawn::spawn_named("herdr-core-reader", move || {
            let mut exit_tx = Some(exit_tx);
            let mut exit_reason = ChildExitReason::WaitFailed;
            loop {
                let (frame_channel, kind, payload) = match read_frame(&mut stdout) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(err) => {
                        warn!(pane_id, err = %err, "core stream read failed");
                        break;
                    }
                };
                if frame_channel == 0 && kind == KIND_DATA {
                    let reply_id = serde_json::from_slice::<Value>(&payload)
                        .ok()
                        .and_then(|message| message.get("id").and_then(Value::as_u64));
                    match reply_id {
                        Some(KILL_REQUEST_ID) => {
                            if shared.request(REMOVE_REQUEST_ID, "terminal.rm").is_err() {
                                break;
                            }
                        }
                        Some(REMOVE_REQUEST_ID) => break,
                        _ => {}
                    }
                    continue;
                }
                if frame_channel != channel {
                    continue;
                }
                match kind {
                    KIND_DATA => {
                        let result = on_read(&payload);
                        for response in result.terminal_responses {
                            if shared.send_response(&response).is_err() {
                                break;
                            }
                        }
                        let consumed = (payload.len() as u32).to_le_bytes();
                        if shared.send(channel, KIND_CREDIT, &consumed).is_err() {
                            break;
                        }
                    }
                    KIND_CLOSE => {
                        exit_reason = exit_reason_from_close(&payload);
                        shared.accepting.store(false, Ordering::Release);
                        if let Some(exit_tx) = exit_tx.take() {
                            let _ = exit_tx.send(exit_reason);
                        }
                        // Keep reading until core confirms the record is gone.
                        if shared.request(REMOVE_REQUEST_ID, "terminal.rm").is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            shared.accepting.store(false, Ordering::Release);
            debug!(pane_id, ?exit_reason, "core stream reader exiting");
            if let Some(exit_tx) = exit_tx.take() {
                let _ = exit_tx.send(exit_reason);
            }
            shared.end_connection();
        })?;
    }

    debug!(
        pane_id,
        address,
        ?pid,
        session,
        "pane running on herdr-core"
    );
    Ok(CoreTerminal {
        handle: CoreIoHandle { shared },
        pid,
        exit: exit_rx,
    })
}
