//! One multiplexed, framed connection to herdr-core.
//!
//! A reader thread demultiplexes frames: JSON-RPC replies on channel 0 wake
//! their callers, and each attach or event channel feeds its own worker thread,
//! so a slow or panicking handler stalls only its own stream.

// Wired into the core backend by a later change.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    fmt,
    io::{self, BufRead, BufReader, Read, Write},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    thread,
    time::Duration,
};

use serde_json::{json, Value};
use tracing::{debug, warn};

pub(crate) const FRAME_HEADER: usize = 9;
pub(crate) const MAX_PAYLOAD: usize = 16 << 20;
pub(crate) const KIND_DATA: u8 = 0;
pub(crate) const KIND_CREDIT: u8 = 1;
pub(crate) const KIND_CLOSE: u8 = 2;
pub(crate) const KIND_RESIZE: u8 = 3;
pub(crate) const KIND_FOCUS: u8 = 4;
pub(crate) const KIND_FACTS: u8 = 5;
pub(crate) const KIND_AUTOMATIC_INPUT: u8 = 6;
pub(crate) const KIND_SIZE_CONTROL: u8 = 7;

pub(crate) const PROTOCOL_GENERATION: u32 = 1;
pub(crate) const FEATURE_AUTOMATIC_INPUT: &str = "automatic_input";
/// `reason` of the synthetic close every stream gets when the connection ends.
pub(crate) const CONNECTION_LOST: &str = "connection_lost";

const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(10);
// Frames can arrive before the attach/subscribe reply is handled; the core's credit window bounds a healthy backlog.
const MAX_ORPHAN_BYTES: usize = 4 << 20;

pub(crate) type BoxReader = Box<dyn Read + Send + 'static>;
pub(crate) type BoxWriter = Box<dyn Write + Send + 'static>;

#[derive(Clone, Debug)]
pub(crate) struct ClientOptions {
    pub call_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            call_timeout: DEFAULT_CALL_TIMEOUT,
        }
    }
}

/// A JSON-RPC error from the core, carried as the inner error of an `io::Error`.
#[derive(Clone, Debug)]
pub(crate) struct CoreError {
    pub code: i64,
    pub message: String,
    pub kind: Option<String>,
    pub hint: Option<String>,
    pub data: Value,
}

impl CoreError {
    fn from_json(error: &Value) -> Self {
        let data = error.get("data").cloned().unwrap_or(Value::Null);
        let text =
            |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: text(error, "message").unwrap_or_default(),
            kind: text(&data, "kind"),
            hint: text(&data, "hint"),
            data,
        }
    }

    fn io_kind(&self) -> io::ErrorKind {
        match self.kind.as_deref() {
            Some("not_found") | Some("machine_unknown") => io::ErrorKind::NotFound,
            Some("denied") => io::ErrorKind::PermissionDenied,
            _ => match self.code {
                -32601 => io::ErrorKind::Unsupported,
                -32600 | -32602 => io::ErrorKind::InvalidInput,
                _ => io::ErrorKind::Other,
            },
        }
    }

    fn into_io(self) -> io::Error {
        io::Error::new(self.io_kind(), self)
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Some(kind) => write!(f, "{} ({kind})", self.message),
            None => write!(f, "{} (code {})", self.message, self.code),
        }
    }
}

impl std::error::Error for CoreError {}

/// The core's error, if `err` came from a JSON-RPC error reply.
pub(crate) fn core_error(err: &io::Error) -> Option<&CoreError> {
    err.get_ref()?.downcast_ref::<CoreError>()
}

/// The core's stable `data.kind`, such as `not_found` or `unavailable`.
pub(crate) fn error_kind(err: &io::Error) -> Option<&str> {
    core_error(err)?.kind.as_deref()
}

/// What an attach stream delivers to its handler, in stream order.
#[derive(Debug, PartialEq)]
pub(crate) enum StreamEvent<'a> {
    Data(&'a [u8]),
    /// Core → observer resize (only with `resize_notifications`).
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Ordered size notice (only with `size_control`).
    SizeControl {
        cols: u16,
        rows: u16,
        leader: bool,
    },
    /// The stream is over: the core's JSON reason (`null` when it answers our
    /// CLOSE), or `{"reason":"connection_lost",...}` when the connection ended.
    Closed(Value),
}

pub(crate) type StreamHandler = Box<dyn FnMut(StreamEvent<'_>) + Send + 'static>;

/// Notifications from an `events.subscribe` channel, in order. Events whose
/// `seq` is not above the latest `missed` snapshot are dropped.
#[derive(Debug, PartialEq)]
pub(crate) enum CoreNotification {
    Event(Value),
    Heartbeat(Value),
    Missed(Value),
    Closed(Value),
}

pub(crate) type EventHandler = Box<dyn FnMut(CoreNotification) + Send + 'static>;

enum Inbound {
    Frame { kind: u8, payload: Vec<u8> },
    Lost(Value),
}

#[derive(Default)]
struct State {
    closed: Option<String>,
    pending: HashMap<u64, mpsc::Sender<io::Result<Value>>>,
    routes: HashMap<u32, mpsc::Sender<Inbound>>,
    orphans: HashMap<u32, Vec<(u8, Vec<u8>)>>,
    orphan_bytes: usize,
}

struct Inner {
    writer: Mutex<BoxWriter>,
    state: Mutex<State>,
    next_id: AtomicU64,
    call_timeout: Duration,
}

fn not_connected(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        format!("herdr-core connection closed: {reason}"),
    )
}

fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn decode_header(header: &[u8; FRAME_HEADER]) -> (u32, u8, usize) {
    let channel = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    (channel, header[4], len)
}

fn close_reason(payload: &[u8]) -> Value {
    if payload.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(payload)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(payload).into_owned()))
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn closed_reason(&self) -> Option<String> {
        self.state().closed.clone()
    }

    fn write_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        if let Some(reason) = self.closed_reason() {
            return Err(not_connected(&reason));
        }
        let result = {
            let mut writer = self
                .writer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            writer.write_all(bytes).and_then(|()| writer.flush())
        };
        if let Err(err) = &result {
            self.lose(format!("write failed: {err}"));
        }
        result
    }

    fn send_frame(&self, channel: u32, kind: u8, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame payload of {} bytes exceeds {MAX_PAYLOAD}",
                    payload.len()
                ),
            ));
        }
        self.write_bytes(&encode_frame(channel, kind, payload))
    }

    /// `plain` sends the request as a JSON line, which only `hello` does.
    fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        plain: bool,
    ) -> io::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut state = self.state();
            if let Some(reason) = &state.closed {
                return Err(not_connected(reason));
            }
            state.pending.insert(id, tx);
        }
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let sent = serde_json::to_vec(&request)
            .map_err(io::Error::other)
            .and_then(|mut bytes| {
                if plain {
                    bytes.push(b'\n');
                    self.write_bytes(&bytes)
                } else {
                    self.send_frame(0, KIND_DATA, &bytes)
                }
            });
        if let Err(err) = sent {
            self.state().pending.remove(&id);
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.state().pending.remove(&id);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("herdr-core call {method} timed out after {timeout:?}"),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(not_connected("reply dropped")),
        }
    }

    fn dispatch_message(&self, bytes: &[u8]) {
        let message: Value = match serde_json::from_slice(bytes) {
            Ok(message) => message,
            Err(err) => {
                warn!(%err, "ignoring unparsable herdr-core message");
                return;
            }
        };
        if message.get("method").is_some() {
            debug!(method = ?message.get("method"), "ignoring herdr-core message on channel 0");
            return;
        }
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            warn!(reply = %message, "herdr-core reply without a numeric id");
            return;
        };
        let result = match message.get("error") {
            Some(error) => Err(CoreError::from_json(error).into_io()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let waiter = self.state().pending.remove(&id);
        match waiter {
            Some(tx) => {
                let _ = tx.send(result);
            }
            None => debug!(id, "herdr-core reply for a call that stopped waiting"),
        }
    }

    fn route(&self, channel: u32, kind: u8, payload: Vec<u8>) {
        let mut state = self.state();
        if let Some(tx) = state.routes.get(&channel) {
            let _ = tx.send(Inbound::Frame { kind, payload });
            if kind == KIND_CLOSE {
                state.routes.remove(&channel);
            }
            return;
        }
        if state.orphan_bytes + payload.len() > MAX_ORPHAN_BYTES {
            warn!(
                channel,
                kind, "dropping herdr-core frame for an unregistered channel"
            );
            return;
        }
        state.orphan_bytes += payload.len();
        state
            .orphans
            .entry(channel)
            .or_default()
            .push((kind, payload));
    }

    fn register(&self, channel: u32, tx: mpsc::Sender<Inbound>) {
        let mut state = self.state();
        let backlog = state.orphans.remove(&channel).unwrap_or_default();
        let mut ended = false;
        for (kind, payload) in backlog {
            state.orphan_bytes = state.orphan_bytes.saturating_sub(payload.len());
            ended |= kind == KIND_CLOSE;
            let _ = tx.send(Inbound::Frame { kind, payload });
        }
        if ended {
            return;
        }
        if let Some(reason) = &state.closed {
            let _ = tx.send(Inbound::Lost(lost_reason(reason)));
            return;
        }
        state.routes.insert(channel, tx);
    }

    /// Ends the connection once: fails every pending call and closes every stream.
    fn lose(&self, reason: String) {
        let (pending, routes) = {
            let mut state = self.state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(reason.clone());
            state.orphans.clear();
            state.orphan_bytes = 0;
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.routes),
            )
        };
        for tx in pending.into_values() {
            let _ = tx.send(Err(not_connected(&reason)));
        }
        let close = lost_reason(&reason);
        for tx in routes.into_values() {
            let _ = tx.send(Inbound::Lost(close.clone()));
        }
    }
}

fn lost_reason(message: &str) -> Value {
    json!({"reason": CONNECTION_LOST, "message": message})
}

fn read_loop(inner: Arc<Inner>, reader: BoxReader) {
    let mut reader = BufReader::new(reader);
    let reason = match read_hello_reply(&inner, &mut reader) {
        Ok(()) => read_frames(&inner, &mut reader),
        Err(reason) => reason,
    };
    if inner.closed_reason().is_none() {
        warn!(%reason, "herdr-core connection ended");
    }
    inner.lose(reason);
}

fn read_hello_reply(inner: &Inner, reader: &mut BufReader<BoxReader>) -> Result<(), String> {
    let mut line = Vec::new();
    match reader.read_until(b'\n', &mut line) {
        Ok(0) => return Err("core closed the connection before hello".into()),
        Ok(_) => {}
        Err(err) => return Err(format!("read failed: {err}")),
    }
    inner.dispatch_message(&line);
    let framed = serde_json::from_slice::<Value>(&line)
        .ok()
        .and_then(|reply| reply.get("result")?.get("framed")?.as_bool())
        .unwrap_or(false);
    if framed {
        Ok(())
    } else {
        Err("hello did not switch to framed mode".into())
    }
}

fn read_frames(inner: &Inner, reader: &mut BufReader<BoxReader>) -> String {
    loop {
        let mut header = [0u8; FRAME_HEADER];
        if let Err(err) = reader.read_exact(&mut header) {
            return match err.kind() {
                io::ErrorKind::UnexpectedEof => "core closed the connection".into(),
                _ => format!("read failed: {err}"),
            };
        }
        let (channel, kind, len) = decode_header(&header);
        if len > MAX_PAYLOAD {
            return format!("frame of {len} bytes exceeds {MAX_PAYLOAD}");
        }
        let mut payload = vec![0; len];
        if let Err(err) = reader.read_exact(&mut payload) {
            return format!("read failed mid-frame: {err}");
        }
        match (channel, kind) {
            (0, KIND_DATA) => inner.dispatch_message(&payload),
            (0, _) => debug!(kind, "ignoring non-data frame on channel 0"),
            _ => inner.route(channel, kind, payload),
        }
    }
}

/// A framed herdr-core connection shared by every pane and the event subscription.
pub(crate) struct CoreClient {
    inner: Arc<Inner>,
    hello: Value,
    features: Vec<String>,
    methods: Vec<String>,
}

impl CoreClient {
    /// Sends `hello` with `framed: true` and starts the reader thread.
    pub(crate) fn connect(
        reader: BoxReader,
        writer: BoxWriter,
        options: ClientOptions,
    ) -> io::Result<Self> {
        let inner = Arc::new(Inner {
            writer: Mutex::new(writer),
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            call_timeout: options.call_timeout,
        });
        let reader_inner = inner.clone();
        thread::Builder::new()
            .name("hc-client-reader".into())
            .spawn(move || read_loop(reader_inner, reader))?;
        let params = json!({"generation": PROTOCOL_GENERATION, "framed": true});
        let hello = match inner.call("hello", params, options.call_timeout, true) {
            Ok(hello) => hello,
            Err(err) => {
                inner.lose(format!("hello failed: {err}"));
                return Err(err);
            }
        };
        if hello.get("framed").and_then(Value::as_bool) != Some(true) {
            inner.lose("hello did not switch to framed mode".into());
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "herdr-core hello did not switch to framed mode",
            ));
        }
        let strings = |key: &str| -> Vec<String> {
            hello
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let features = strings("features");
        let methods = strings("methods");
        Ok(Self {
            inner,
            hello,
            features,
            methods,
        })
    }

    pub(crate) fn hello(&self) -> &Value {
        &self.hello
    }

    pub(crate) fn features(&self) -> &[String] {
        &self.features
    }

    pub(crate) fn methods(&self) -> &[String] {
        &self.methods
    }

    pub(crate) fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    /// One JSON-RPC call with the default timeout; safe from any thread.
    /// Use `attach` and `subscribe` instead for methods that open a channel.
    pub(crate) fn call(&self, method: &str, params: Value) -> io::Result<Value> {
        self.inner
            .call(method, params, self.inner.call_timeout, false)
    }

    pub(crate) fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        self.inner.call(method, params, timeout, false)
    }

    /// `terminal.attach`, then routes the returned channel to `handler` on its own thread.
    pub(crate) fn attach(
        &self,
        params: Value,
        handler: StreamHandler,
    ) -> io::Result<(Value, StreamHandle)> {
        let reply = self.call("terminal.attach", params)?;
        let channel = reply_channel(&reply, "terminal.attach")?;
        let automatic_input = self.has_feature(FEATURE_AUTOMATIC_INPUT)
            && reply.get("automatic_input").and_then(Value::as_bool) == Some(true);
        let shared = self.open_channel(channel, automatic_input, move |shared, rx| {
            run_stream_worker(shared, rx, handler)
        })?;
        Ok((reply, StreamHandle { shared }))
    }

    /// `events.subscribe`, then delivers its notifications to `handler` on its own thread.
    pub(crate) fn subscribe(
        &self,
        params: Value,
        handler: EventHandler,
    ) -> io::Result<(Value, EventSubscription)> {
        let reply = self.call("events.subscribe", params)?;
        let channel = reply_channel(&reply, "events.subscribe")?;
        let shared = self.open_channel(channel, false, move |shared, rx| {
            run_event_worker(shared, rx, handler)
        })?;
        Ok((reply, EventSubscription { shared }))
    }

    fn open_channel(
        &self,
        channel: u32,
        automatic_input: bool,
        worker: impl FnOnce(Arc<StreamShared>, mpsc::Receiver<Inbound>) + Send + 'static,
    ) -> io::Result<Arc<StreamShared>> {
        let shared = Arc::new(StreamShared {
            inner: self.inner.clone(),
            channel,
            automatic_input,
            open: AtomicBool::new(true),
        });
        let (tx, rx) = mpsc::channel();
        let worker_shared = shared.clone();
        if let Err(err) = thread::Builder::new()
            .name(format!("hc-channel-{channel}"))
            .spawn(move || worker(worker_shared, rx))
        {
            let _ = shared.close();
            return Err(err);
        }
        self.inner.register(channel, tx);
        Ok(shared)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed_reason().is_some()
    }

    pub(crate) fn closed_reason(&self) -> Option<String> {
        self.inner.closed_reason()
    }

    /// Fails pending calls, closes streams and drops the writer so the transport can end.
    pub(crate) fn shutdown(&self) {
        self.inner.lose("client shut down".into());
        let mut writer = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *writer = Box::new(io::sink());
    }
}

impl Drop for CoreClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reply_channel(reply: &Value, method: &str) -> io::Result<u32> {
    reply
        .get("channel")
        .and_then(Value::as_u64)
        .and_then(|channel| u32::try_from(channel).ok())
        .filter(|channel| *channel != 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{method} reply has no stream channel"),
            )
        })
}

struct StreamShared {
    inner: Arc<Inner>,
    channel: u32,
    automatic_input: bool,
    open: AtomicBool,
}

impl StreamShared {
    fn send(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        if !self.open.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("herdr-core channel {} is closed", self.channel),
            ));
        }
        self.inner.send_frame(self.channel, kind, payload)
    }

    fn send_chunked(&self, kind: u8, bytes: &[u8]) -> io::Result<()> {
        bytes
            .chunks(MAX_PAYLOAD)
            .try_for_each(|chunk| self.send(kind, chunk))
    }

    fn credit(&self, bytes: usize) {
        if bytes == 0 || !self.open.load(Ordering::Acquire) {
            return;
        }
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        if let Err(err) = self.send(KIND_CREDIT, &bytes.to_le_bytes()) {
            debug!(channel = self.channel, %err, "could not acknowledge herdr-core output");
        }
    }

    fn close(&self) -> io::Result<()> {
        if !self.open.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.send_frame(self.channel, KIND_CLOSE, &[])
    }

    fn handler_panicked(&self) {
        warn!(
            channel = self.channel,
            "herdr-core channel handler panicked; detaching"
        );
        if let Err(err) = self.close() {
            debug!(channel = self.channel, %err, "could not detach after handler panic");
        }
    }
}

/// Sends input and control frames on one attach stream. Dropping it does not detach.
#[derive(Clone)]
pub(crate) struct StreamHandle {
    shared: Arc<StreamShared>,
}

impl StreamHandle {
    pub(crate) fn channel(&self) -> u32 {
        self.shared.channel
    }

    /// Whether AUTOMATIC_INPUT was negotiated by both `hello` and the attach reply.
    pub(crate) fn automatic_input(&self) -> bool {
        self.shared.automatic_input
    }

    pub(crate) fn is_open(&self) -> bool {
        self.shared.open.load(Ordering::Acquire)
    }

    pub(crate) fn send_data(&self, bytes: &[u8]) -> io::Result<()> {
        self.shared.send_chunked(KIND_DATA, bytes)
    }

    /// Terminal-generated replies; sent as DATA when AUTOMATIC_INPUT was not negotiated.
    pub(crate) fn send_automatic_input(&self, bytes: &[u8]) -> io::Result<()> {
        let kind = if self.shared.automatic_input {
            KIND_AUTOMATIC_INPUT
        } else {
            KIND_DATA
        };
        self.shared.send_chunked(kind, bytes)
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let mut payload = [0u8; 4];
        payload[..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..].copy_from_slice(&rows.to_le_bytes());
        self.shared.send(KIND_RESIZE, &payload)
    }

    pub(crate) fn focus(&self, focused: bool) -> io::Result<()> {
        self.shared.send(KIND_FOCUS, &[u8::from(focused)])
    }

    pub(crate) fn facts(&self, facts: &Value) -> io::Result<()> {
        let payload = serde_json::to_vec(facts).map_err(io::Error::other)?;
        self.shared.send(KIND_FACTS, &payload)
    }

    /// Extra credit beyond the automatic acknowledgement after each handler call.
    pub(crate) fn credit(&self, bytes: u32) -> io::Result<()> {
        self.shared.send(KIND_CREDIT, &bytes.to_le_bytes())
    }

    /// Detaches; the handler later gets `Closed(null)` from the core's answer.
    pub(crate) fn close(&self) -> io::Result<()> {
        self.shared.close()
    }
}

/// An `events.subscribe` channel.
pub(crate) struct EventSubscription {
    shared: Arc<StreamShared>,
}

impl EventSubscription {
    pub(crate) fn channel(&self) -> u32 {
        self.shared.channel
    }

    pub(crate) fn is_open(&self) -> bool {
        self.shared.open.load(Ordering::Acquire)
    }

    pub(crate) fn close(&self) -> io::Result<()> {
        self.shared.close()
    }
}

fn deliver<T>(handler: &mut dyn FnMut(T), value: T) -> bool {
    catch_unwind(AssertUnwindSafe(|| handler(value))).is_ok()
}

fn u16_at(payload: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([payload[at], payload[at + 1]])
}

fn run_stream_worker(
    shared: Arc<StreamShared>,
    rx: mpsc::Receiver<Inbound>,
    mut handler: StreamHandler,
) {
    let mut healthy = true;
    let mut call = |event: StreamEvent<'_>, healthy: &mut bool| {
        if *healthy && !deliver(&mut handler, event) {
            *healthy = false;
            shared.handler_panicked();
        }
    };
    while let Ok(inbound) = rx.recv() {
        match inbound {
            Inbound::Frame {
                kind: KIND_DATA,
                payload,
            } => {
                call(StreamEvent::Data(&payload), &mut healthy);
                shared.credit(payload.len());
            }
            Inbound::Frame {
                kind: KIND_RESIZE,
                payload,
            } if payload.len() >= 4 => {
                let (cols, rows) = (u16_at(&payload, 0), u16_at(&payload, 2));
                call(StreamEvent::Resize { cols, rows }, &mut healthy);
            }
            Inbound::Frame {
                kind: KIND_SIZE_CONTROL,
                payload,
            } if payload.len() >= 5 => {
                let event = StreamEvent::SizeControl {
                    cols: u16_at(&payload, 0),
                    rows: u16_at(&payload, 2),
                    leader: payload[4] & 1 == 1,
                };
                call(event, &mut healthy);
            }
            Inbound::Frame {
                kind: KIND_CLOSE,
                payload,
            } => {
                shared.open.store(false, Ordering::Release);
                call(StreamEvent::Closed(close_reason(&payload)), &mut healthy);
                return;
            }
            Inbound::Lost(reason) => {
                shared.open.store(false, Ordering::Release);
                call(StreamEvent::Closed(reason), &mut healthy);
                return;
            }
            Inbound::Frame { kind, .. } => {
                debug!(
                    channel = shared.channel,
                    kind, "ignoring herdr-core stream frame"
                );
            }
        }
    }
}

/// Parses one event line; `missed_seq` tracks the latest snapshot so stale events are dropped.
fn parse_notification(line: &[u8], missed_seq: &mut Option<u64>) -> Option<CoreNotification> {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut message: Value = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(err) => {
            warn!(%err, "ignoring unparsable herdr-core event line");
            return None;
        }
    };
    let params = message
        .get_mut("params")
        .map(Value::take)
        .unwrap_or(Value::Null);
    let seq = params.get("seq").and_then(Value::as_u64);
    match message.get("method").and_then(Value::as_str) {
        Some("event") => match (seq, *missed_seq) {
            (Some(seq), Some(missed)) if seq <= missed => None,
            _ => Some(CoreNotification::Event(params)),
        },
        Some("heartbeat") => Some(CoreNotification::Heartbeat(params)),
        Some("missed") => {
            if seq.is_some() {
                *missed_seq = seq;
            }
            Some(CoreNotification::Missed(params))
        }
        other => {
            debug!(method = ?other, "ignoring herdr-core event notification");
            None
        }
    }
}

fn run_event_worker(
    shared: Arc<StreamShared>,
    rx: mpsc::Receiver<Inbound>,
    mut handler: EventHandler,
) {
    let mut healthy = true;
    let mut buffer = Vec::new();
    let mut missed_seq = None;
    let mut call = |notification: CoreNotification, healthy: &mut bool| {
        if *healthy && !deliver(&mut handler, notification) {
            *healthy = false;
            shared.handler_panicked();
        }
    };
    while let Ok(inbound) = rx.recv() {
        match inbound {
            Inbound::Frame {
                kind: KIND_DATA,
                payload,
            } => {
                buffer.extend_from_slice(&payload);
                while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=end).collect();
                    if let Some(notification) = parse_notification(&line, &mut missed_seq) {
                        call(notification, &mut healthy);
                    }
                }
                shared.credit(payload.len());
            }
            Inbound::Frame {
                kind: KIND_CLOSE,
                payload,
            } => {
                shared.open.store(false, Ordering::Release);
                call(
                    CoreNotification::Closed(close_reason(&payload)),
                    &mut healthy,
                );
                return;
            }
            Inbound::Lost(reason) => {
                shared.open.store(false, Ordering::Release);
                call(CoreNotification::Closed(reason), &mut healthy);
                return;
            }
            Inbound::Frame { kind, .. } => {
                debug!(
                    channel = shared.channel,
                    kind, "ignoring herdr-core event frame"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Condvar;
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct Pipe {
        state: Mutex<(VecDeque<u8>, bool)>,
        ready: Condvar,
    }

    struct PipeReader(Arc<Pipe>);
    struct PipeWriter(Arc<Pipe>);

    fn pipe() -> (PipeReader, PipeWriter) {
        let pipe = Arc::new(Pipe::default());
        (PipeReader(pipe.clone()), PipeWriter(pipe))
    }

    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut state = self.0.state.lock().unwrap();
            while state.0.is_empty() && !state.1 {
                state = self.0.ready.wait(state).unwrap();
            }
            let n = buf.len().min(state.0.len());
            for (slot, byte) in buf.iter_mut().zip(state.0.drain(..n)) {
                *slot = byte;
            }
            Ok(n)
        }
    }

    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.state.lock().unwrap().0.extend(buf);
            self.0.ready.notify_all();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for PipeWriter {
        fn drop(&mut self) {
            self.0.state.lock().unwrap().1 = true;
            self.0.ready.notify_all();
        }
    }

    type Frame = (u32, u8, Vec<u8>);

    /// The core side of an in-process connection; the test drives every reply.
    struct FakeCore {
        out: Arc<Mutex<Option<PipeWriter>>>,
        hello: mpsc::Receiver<Value>,
        calls: mpsc::Receiver<Value>,
        frames: mpsc::Receiver<Frame>,
    }

    impl FakeCore {
        fn start(features: &[&str]) -> (CoreClient, FakeCore) {
            let (client_reader, core_writer) = pipe();
            let (core_reader, client_writer) = pipe();
            let out = Arc::new(Mutex::new(Some(core_writer)));
            let (hello_tx, hello) = mpsc::channel();
            let (calls_tx, calls) = mpsc::channel();
            let (frames_tx, frames) = mpsc::channel();
            let features: Vec<String> = features.iter().map(|f| f.to_string()).collect();
            let core_out = out.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(core_reader);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": {
                    "generation": 1, "version": "0.0.0-test", "core": {}, "framed": true,
                    "methods": ["hello", "terminal.attach", "events.subscribe"],
                    "features": features,
                }});
                let _ = hello_tx.send(request);
                if let Some(writer) = core_out.lock().unwrap().as_mut() {
                    writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
                }
                loop {
                    let mut header = [0u8; FRAME_HEADER];
                    if reader.read_exact(&mut header).is_err() {
                        return;
                    }
                    let (channel, kind, len) = decode_header(&header);
                    let mut payload = vec![0; len];
                    reader.read_exact(&mut payload).unwrap();
                    if channel == 0 {
                        let _ = calls_tx.send(serde_json::from_slice(&payload).unwrap());
                    } else {
                        let _ = frames_tx.send((channel, kind, payload));
                    }
                }
            });
            let client = CoreClient::connect(
                Box::new(client_reader),
                Box::new(client_writer),
                ClientOptions::default(),
            )
            .unwrap();
            (
                client,
                FakeCore {
                    out,
                    hello,
                    calls,
                    frames,
                },
            )
        }

        fn send(&self, channel: u32, kind: u8, payload: &[u8]) {
            let mut out = self.out.lock().unwrap();
            out.as_mut()
                .unwrap()
                .write_all(&encode_frame(channel, kind, payload))
                .unwrap();
        }

        fn next_call(&self) -> Value {
            self.calls.recv_timeout(WAIT).expect("a call")
        }

        fn reply(&self, call: &Value, result: Value) {
            let message = json!({"jsonrpc": "2.0", "id": call["id"], "result": result});
            self.send(0, KIND_DATA, &serde_json::to_vec(&message).unwrap());
        }

        fn reply_error(&self, call: &Value, error: Value) {
            let message = json!({"jsonrpc": "2.0", "id": call["id"], "error": error});
            self.send(0, KIND_DATA, &serde_json::to_vec(&message).unwrap());
        }

        fn next_frame(&self) -> Frame {
            self.frames.recv_timeout(WAIT).expect("a frame")
        }

        fn no_frame_within(&self, wait: Duration) {
            if let Ok(frame) = self.frames.recv_timeout(wait) {
                panic!("unexpected frame {frame:?}");
            }
        }

        fn disconnect(&self) {
            self.out.lock().unwrap().take();
        }

        /// Answers the next call, which must be `terminal.attach`, with `channel`.
        fn attach(
            &self,
            client: &CoreClient,
            channel: u32,
            automatic_input: bool,
            handler: StreamHandler,
        ) -> StreamHandle {
            thread::scope(|scope| {
                let attaching = scope.spawn(|| {
                    client.attach(json!({"terminal": "t1", "cols": 80, "rows": 24}), handler)
                });
                let call = self.next_call();
                assert_eq!(call["method"], "terminal.attach");
                self.reply(
                    &call,
                    json!({"channel": channel, "terminal": {}, "automatic_input": automatic_input,
                           "resize_notifications": false, "size_control": false}),
                );
                attaching.join().unwrap().unwrap().1
            })
        }
    }

    fn recording_handler() -> (StreamHandler, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let handler: StreamHandler = Box::new(move |event| {
            let text = match event {
                StreamEvent::Data(bytes) => format!("data:{}", String::from_utf8_lossy(bytes)),
                StreamEvent::Closed(reason) => format!("closed:{reason}"),
                other => format!("{other:?}"),
            };
            let _ = tx.send(text);
        });
        (handler, rx)
    }

    fn credit_of(frame: &Frame) -> u32 {
        assert_eq!(frame.1, KIND_CREDIT, "expected CREDIT, got {frame:?}");
        u32::from_le_bytes(frame.2.as_slice().try_into().unwrap())
    }

    #[test]
    fn hello_negotiates_framed_mode_and_exposes_features_and_methods() {
        let (client, fake) = FakeCore::start(&["automatic_input", "size_control"]);
        let hello = fake.hello.recv_timeout(WAIT).unwrap();
        assert_eq!(hello["method"], "hello");
        assert_eq!(hello["params"]["framed"], true);
        assert_eq!(hello["params"]["generation"], PROTOCOL_GENERATION);
        assert_eq!(client.features(), ["automatic_input", "size_control"]);
        assert!(client.has_feature(FEATURE_AUTOMATIC_INPUT));
        assert!(client.methods().iter().any(|m| m == "terminal.attach"));
        assert_eq!(client.hello()["version"], "0.0.0-test");
        assert!(!client.is_closed());
    }

    #[test]
    fn concurrent_calls_are_matched_by_id() {
        let (client, fake) = FakeCore::start(&[]);
        thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|n| {
                    let client = &client;
                    scope.spawn(move || (n, client.call("echo", json!({"n": n})).unwrap()))
                })
                .collect();
            let calls: Vec<Value> = (0..8).map(|_| fake.next_call()).collect();
            for call in calls.iter().rev() {
                fake.reply(call, json!({"n": call["params"]["n"]}));
            }
            for caller in callers {
                let (n, result) = caller.join().unwrap();
                assert_eq!(result["n"], n);
            }
        });
    }

    #[test]
    fn errors_map_to_io_errors_with_the_core_kind() {
        let (client, fake) = FakeCore::start(&[]);
        thread::scope(|scope| {
            let call = scope.spawn(|| client.call("terminal.kill", json!({"terminal": "t9"})));
            let request = fake.next_call();
            fake.reply_error(
                &request,
                json!({"code": -32000, "message": "no terminal t9",
                       "data": {"kind": "not_found", "hint": "list them with hc ls"}}),
            );
            let err = call.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            assert_eq!(error_kind(&err), Some("not_found"));
            let core = core_error(&err).unwrap();
            assert_eq!(core.hint.as_deref(), Some("list them with hc ls"));
            assert_eq!(core.message, "no terminal t9");

            let call = scope.spawn(|| client.call("nope", json!({})));
            let request = fake.next_call();
            fake.reply_error(
                &request,
                json!({"code": -32601, "message": "method not found"}),
            );
            let err = call.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            assert_eq!(error_kind(&err), None);
        });

        let err = client
            .call_with_timeout("slow", json!({}), Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let late = fake.next_call();
        fake.reply(&late, json!("too late"));
        thread::scope(|scope| {
            let call = scope.spawn(|| client.call("next", json!({})));
            let request = fake.next_call();
            assert_eq!(request["method"], "next");
            fake.reply(&request, json!("ok"));
            assert_eq!(call.join().unwrap().unwrap(), json!("ok"));
        });
    }

    #[test]
    fn stream_credit_follows_the_handler_and_a_slow_stream_blocks_nothing_else() {
        let (client, fake) = FakeCore::start(&[]);
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (seen_tx, seen_rx) = mpsc::channel();
        let slow: StreamHandler = Box::new(move |event| {
            if let StreamEvent::Data(bytes) = &event {
                let _ = seen_tx.send(bytes.len());
                let _ = gate_rx.recv();
            }
        });
        let slow_stream = fake.attach(&client, 7, false, slow);
        let (fast, fast_rx) = recording_handler();
        let fast_stream = fake.attach(&client, 8, false, fast);

        fake.send(7, KIND_DATA, b"hello");
        assert_eq!(seen_rx.recv_timeout(WAIT).unwrap(), 5);
        fake.send(7, KIND_DATA, b"queued");
        fake.no_frame_within(Duration::from_millis(100));

        fake.send(8, KIND_DATA, b"other");
        assert_eq!(fast_rx.recv_timeout(WAIT).unwrap(), "data:other");
        let frame = fake.next_frame();
        assert_eq!((frame.0, credit_of(&frame)), (8, 5));
        thread::scope(|scope| {
            let call = scope.spawn(|| client.call("terminal.list", json!({})));
            let request = fake.next_call();
            fake.reply(&request, json!({"terminals": []}));
            assert!(call.join().unwrap().is_ok());
        });

        gate_tx.send(()).unwrap();
        let frame = fake.next_frame();
        assert_eq!((frame.0, credit_of(&frame)), (7, 5));
        assert_eq!(seen_rx.recv_timeout(WAIT).unwrap(), 6);
        gate_tx.send(()).unwrap();
        let frame = fake.next_frame();
        assert_eq!((frame.0, credit_of(&frame)), (7, 6));

        fast_stream.send_data(b"ls\r").unwrap();
        fast_stream.resize(100, 30).unwrap();
        fast_stream.focus(true).unwrap();
        fast_stream.facts(&json!({"fg": "#ffffff"})).unwrap();
        fast_stream.credit(42).unwrap();
        assert_eq!(fake.next_frame(), (8, KIND_DATA, b"ls\r".to_vec()));
        assert_eq!(fake.next_frame(), (8, KIND_RESIZE, vec![100, 0, 30, 0]));
        assert_eq!(fake.next_frame(), (8, KIND_FOCUS, vec![1]));
        assert_eq!(
            fake.next_frame(),
            (8, KIND_FACTS, br##"{"fg":"#ffffff"}"##.to_vec())
        );
        assert_eq!(credit_of(&fake.next_frame()), 42);

        fake.send(
            8,
            KIND_CLOSE,
            br#"{"reason":"exited","exit_code":0,"signal":null}"#,
        );
        let closed = fast_rx.recv_timeout(WAIT).unwrap();
        assert!(
            closed.starts_with("closed:") && closed.contains("\"exited\""),
            "{closed}"
        );
        let deadline = Instant::now() + WAIT;
        while fast_stream.is_open() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(
            fast_stream.send_data(b"x").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );

        slow_stream.close().unwrap();
        assert_eq!(fake.next_frame(), (7, KIND_CLOSE, Vec::new()));
        assert!(slow_stream.send_data(b"x").is_err());
    }

    #[test]
    fn a_panicking_handler_detaches_its_stream_only() {
        let (client, fake) = FakeCore::start(&[]);
        let _boom = fake.attach(&client, 3, false, Box::new(|_| panic!("handler bug")));
        let (handler, rx) = recording_handler();
        let _ok = fake.attach(&client, 4, false, handler);

        fake.send(3, KIND_DATA, b"x");
        assert_eq!(fake.next_frame(), (3, KIND_CLOSE, Vec::new()));
        fake.send(4, KIND_DATA, b"still here");
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "data:still here");
        thread::scope(|scope| {
            let call = scope.spawn(|| client.call("ping", json!({})));
            let request = fake.next_call();
            fake.reply(&request, json!(true));
            assert_eq!(call.join().unwrap().unwrap(), json!(true));
        });
    }

    #[test]
    fn automatic_input_falls_back_to_data_unless_negotiated_both_ways() {
        for (features, reply, kind) in [
            (&[][..], true, KIND_DATA),
            (&["automatic_input"][..], false, KIND_DATA),
            (&["automatic_input"][..], true, KIND_AUTOMATIC_INPUT),
        ] {
            let (client, fake) = FakeCore::start(features);
            let (handler, _rx) = recording_handler();
            let stream = fake.attach(&client, 2, reply, handler);
            assert_eq!(stream.automatic_input(), kind == KIND_AUTOMATIC_INPUT);
            stream.send_automatic_input(b"\x1b[1;1R").unwrap();
            assert_eq!(fake.next_frame(), (2, kind, b"\x1b[1;1R".to_vec()));
        }
    }

    #[test]
    fn events_arrive_in_order_and_stale_events_after_missed_are_dropped() {
        let (client, fake) = FakeCore::start(&[]);
        let (tx, rx) = mpsc::channel();
        let handler: EventHandler = Box::new(move |notification| {
            let text = match notification {
                CoreNotification::Event(p) => format!("event:{}", p["seq"]),
                CoreNotification::Heartbeat(p) => format!("heartbeat:{}", p["seq"]),
                CoreNotification::Missed(p) => format!("missed:{}", p["seq"]),
                CoreNotification::Closed(r) => format!("closed:{}", r["reason"]),
            };
            let _ = tx.send(text);
        });
        let line = |method: &str, seq: u64| {
            format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{{"seq":{seq}}}}}"#) + "\n"
        };
        let stream = [
            line("heartbeat", 0),
            line("event", 1),
            line("event", 2),
            line("missed", 5),
            line("event", 4),
            line("event", 5),
            line("heartbeat", 5),
            line("event", 6),
        ]
        .concat()
        .into_bytes();
        let (early, rest) = stream.split_at(70);
        let (middle, late) = rest.split_at(rest.len() / 2);

        let subscription = thread::scope(|scope| {
            let subscribing = scope.spawn(|| client.subscribe(json!({}), handler));
            let call = fake.next_call();
            assert_eq!(call["method"], "events.subscribe");
            fake.send(9, KIND_DATA, early);
            fake.reply(&call, json!({"seq": 0, "terminals": [], "channel": 9}));
            let (reply, subscription) = subscribing.join().unwrap().unwrap();
            assert_eq!(reply["seq"], 0);
            subscription
        });
        assert_eq!(subscription.channel(), 9);
        fake.send(9, KIND_DATA, middle);
        fake.send(9, KIND_DATA, late);

        let got: Vec<String> = (0..6).map(|_| rx.recv_timeout(WAIT).unwrap()).collect();
        assert_eq!(
            got,
            [
                "heartbeat:0",
                "event:1",
                "event:2",
                "missed:5",
                "heartbeat:5",
                "event:6"
            ]
        );
        let credited: u32 = (0..3)
            .map(|_| {
                let frame = fake.next_frame();
                assert_eq!(frame.0, 9);
                credit_of(&frame)
            })
            .sum();
        assert_eq!(credited as usize, stream.len());

        fake.send(9, KIND_CLOSE, b"");
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "closed:null");
    }

    #[test]
    fn connection_loss_fails_calls_closes_streams_and_reports_closed() {
        let (client, fake) = FakeCore::start(&[]);
        let (handler, rx) = recording_handler();
        let stream = fake.attach(&client, 3, false, handler);
        let (events_tx, events_rx) = mpsc::channel();
        let subscription = thread::scope(|scope| {
            let subscribing = scope.spawn(|| {
                client.subscribe(
                    json!({}),
                    Box::new(move |n| {
                        let _ = events_tx.send(n);
                    }),
                )
            });
            let call = fake.next_call();
            fake.reply(&call, json!({"seq": 0, "terminals": [], "channel": 4}));
            subscribing.join().unwrap().unwrap().1
        });

        thread::scope(|scope| {
            let pending = scope.spawn(|| client.call("terminal.wait", json!({})));
            fake.next_call();
            fake.disconnect();
            let err = pending.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        });

        let closed = rx.recv_timeout(WAIT).unwrap();
        assert!(closed.contains(CONNECTION_LOST), "{closed}");
        match events_rx.recv_timeout(WAIT).unwrap() {
            CoreNotification::Closed(reason) => assert_eq!(reason["reason"], CONNECTION_LOST),
            other => panic!("expected a close, got {other:?}"),
        }
        assert!(client.is_closed());
        assert!(client.closed_reason().is_some());
        assert_eq!(
            client.call("terminal.list", json!({})).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(stream.send_data(b"x").is_err());
        assert!(!subscription.is_open());
    }
}
