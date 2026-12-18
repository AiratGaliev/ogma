//! DAP transport over the backend-neutral Ogma DebuggerPort.
//!
//! The crate owns DAP framing, request/response translation, event delivery and
//! IDE reference lifetimes. It never depends on interpreter VM or Runtime internals.

#![cfg(feature = "dap")]

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use ogma_embedding::{
    Breakpoint, DebugSourceFile, DebugValue, DebuggerEvent, DebuggerHandle, DebuggerPort,
    ExceptionEvent, InspectedProperty, StackFrameSnapshot, StoppedEvent,
};
use serde_json::{Map, Value, json};

const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_VARIABLES: usize = 128;
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Error returned by DAP request translation or an Ogma debug session.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DapError {
    message: String,
}

impl DapError {
    /// Creates a protocol error with a bounded, user-facing message.
    pub fn new(message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > 2048 {
            let mut end = 2048;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        Self { message }
    }

    /// Returns the diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for DapError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DapError {}

impl From<io::Error> for DapError {
    fn from(error: io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<ogma_embedding::DebuggerError> for DapError {
    fn from(error: ogma_embedding::DebuggerError) -> Self {
        Self::new(error.to_string())
    }
}

/// Completion information reported when a launched debuggee exits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DebuggeeExit {
    /// Process-style exit code; zero indicates normal completion.
    pub exit_code: i32,
    /// Optional diagnostic emitted before termination.
    pub message: Option<String>,
}

/// Host-owned execution session exposed to one DAP client.
///
/// Implementations must keep Runtime/Context and DebuggerSession on their owner
/// thread. The DAP server calls only this trait and the thread-safe DebuggerPort.
pub trait DebuggeeSession: Send {
    /// Returns the backend-neutral, thread-safe command port.
    fn debugger(&self) -> &dyn DebuggerPort;
    /// Returns canonical source identities indexed by the loaded debug session.
    fn source_files(&self) -> &[DebugSourceFile];
    /// Returns the root used to resolve IDE source paths.
    fn source_root(&self) -> &Path;
    /// Sets or replaces one source breakpoint during the launch handshake or execution.
    fn set_breakpoint(
        &mut self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
    ) -> Result<Breakpoint, DapError>;
    /// Removes a breakpoint by the backend's opaque identity.
    fn remove_breakpoint(&mut self, id: &str) -> Result<bool, DapError>;
    /// Starts execution after the DAP configuration handshake.
    fn start(&mut self) -> Result<(), DapError>;
    /// Detaches the IDE and optionally requests termination of a host-owned debuggee.
    fn disconnect(&mut self, terminate_debuggee: bool) -> Result<(), DapError>;
    /// Requests termination while keeping the DAP connection open for completion events.
    ///
    /// The implementation must not report completion until the owner confirms that execution
    /// has finished. Hosts without a cancellation mechanism should return an error.
    fn terminate(&mut self) -> Result<(), DapError>;
    /// Returns and consumes the execution completion, when the host owns a launched task.
    fn take_exit(&mut self) -> Option<DebuggeeExit> {
        None
    }
    /// Returns true only after owner-thread execution has actually completed.
    ///
    /// Detaching the debugger controller does not by itself finish the execution.
    fn is_finished(&self) -> bool {
        false
    }
}

/// Host integration point for DAP launch and attach requests.
pub trait DebuggeeProvider: Send {
    /// Creates a fresh Runtime/Context debug session for DAP `launch`.
    fn launch(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError>;
    /// Supplies an already-running Runtime/Context session for DAP `attach`.
    fn attach(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError>;
}

/// DAP provider for a session that an embedding application has already started.
pub struct AttachedDebuggeeProvider {
    session: Option<Box<dyn DebuggeeSession>>,
}

impl AttachedDebuggeeProvider {
    /// Creates a provider that can attach exactly once to the supplied session.
    pub fn new(session: impl DebuggeeSession + 'static) -> Self {
        Self {
            session: Some(Box::new(session)),
        }
    }
}

impl DebuggeeProvider for AttachedDebuggeeProvider {
    fn launch(
        &mut self,
        _arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError> {
        Err(DapError::new(
            "this DAP endpoint exposes an existing session; use attach",
        ))
    }

    fn attach(
        &mut self,
        _arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError> {
        self.session
            .take()
            .ok_or_else(|| DapError::new("the attached debug session was already consumed"))
    }
}

/// A DAP session backed by an already active interpreter DebuggerHandle.
///
/// Pass the same cancellation token that was supplied to Context execution when
/// the host wants DAP `disconnect(terminateDebuggee=true)` to stop the execution.
pub struct AttachedDebuggeeSession {
    debugger: DebuggerHandle,
    sources: Vec<DebugSourceFile>,
    source_root: PathBuf,
    cancellation: Option<ogma_embedding::CancellationToken>,
}

impl AttachedDebuggeeSession {
    /// Wraps an active interpreter session for DAP attach.
    pub fn new(
        debugger: DebuggerHandle,
        sources: Vec<DebugSourceFile>,
        source_root: impl Into<PathBuf>,
        cancellation: Option<ogma_embedding::CancellationToken>,
    ) -> Self {
        Self {
            debugger,
            sources,
            source_root: source_root.into(),
            cancellation,
        }
    }
}

impl DebuggeeSession for AttachedDebuggeeSession {
    fn debugger(&self) -> &dyn DebuggerPort {
        &self.debugger
    }

    fn source_files(&self) -> &[DebugSourceFile] {
        &self.sources
    }

    fn source_root(&self) -> &Path {
        &self.source_root
    }

    fn set_breakpoint(
        &mut self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
    ) -> Result<Breakpoint, DapError> {
        self.debugger
            .set_breakpoint(source_id, line, column, sha256, None)
            .map_err(Into::into)
    }

    fn remove_breakpoint(&mut self, id: &str) -> Result<bool, DapError> {
        self.debugger
            .remove_breakpoint(id.to_owned())
            .map_err(Into::into)
    }

    fn start(&mut self) -> Result<(), DapError> {
        Ok(())
    }

    fn disconnect(&mut self, terminate_debuggee: bool) -> Result<(), DapError> {
        request_termination(terminate_debuggee, self.cancellation.as_ref())?;
        if self.debugger.backend_capabilities().get("safeInspection") == Some(&true) {
            self.debugger.detach()?;
        }
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), DapError> {
        request_termination(true, self.cancellation.as_ref())?;
        if self.debugger.backend_capabilities().get("safeInspection") == Some(&true) {
            // A paused interpreter waits for a debugger command; detach releases the pause so
            // that the next owner-thread safepoint can observe the cancellation token.
            self.debugger.detach()?;
        }
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.debugger
            .backend_capabilities()
            .get("executionFinished")
            .is_some_and(|finished| *finished)
    }
}

fn request_termination(
    terminate_debuggee: bool,
    cancellation: Option<&ogma_embedding::CancellationToken>,
) -> Result<(), DapError> {
    if !terminate_debuggee {
        return Ok(());
    }
    let cancellation = cancellation.ok_or_else(|| {
        DapError::new(
            "the attached host did not provide a cancellation token; termination is unavailable",
        )
    })?;
    cancellation.cancel();
    Ok(())
}

/// DAP server over caller-provided byte streams.
///
/// One server instance serves one IDE connection and one debug session.
pub struct DapServer<P> {
    provider: P,
}

impl<P: DebuggeeProvider + 'static> DapServer<P> {
    /// Creates a DAP server with host-defined launch and attach integration.
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    /// Serves DAP over Content-Length framed streams.
    ///
    /// The reader is isolated on a dedicated thread so asynchronous debugger
    /// events can be delivered while no client request is arriving.
    pub fn serve<R, W>(mut self, reader: R, writer: W) -> io::Result<()>
    where
        R: Read + Send + 'static,
        W: Write,
    {
        let (input_tx, input_rx) = mpsc::sync_channel(64);
        thread::Builder::new()
            .name("ogma-dap-reader".to_owned())
            .spawn(move || read_loop(reader, input_tx))?;

        let mut connection = Connection::new(writer);
        let mut session: Option<Box<dyn DebuggeeSession>> = None;
        let mut initialized = false;
        let mut configured = false;
        let mut started = false;
        let mut pending_start_response: Option<Value> = None;
        let mut disconnected = false;
        let mut session_ended = false;
        let mut event_stream_closed = false;
        let mut adapter = RequestAdapter::new();

        let result = (|| -> io::Result<()> {
            while !disconnected {
                match input_rx.recv_timeout(INPUT_POLL_INTERVAL) {
                    Ok(Input::Message(message)) => {
                        let request_command =
                            message.get("command").and_then(Value::as_str).unwrap_or("");
                        let (response, command) = if session_ended
                            && request_command != "disconnect"
                        {
                            let mut response = json!({
                                "seq":0,
                                "type":"response",
                                "request_seq":message.get("seq").and_then(Value::as_u64).unwrap_or(0),
                                "success":false,
                                "command":request_command
                            });
                            response["message"] = json!("debug session has terminated");
                            (response, ServerCommand::None)
                        } else {
                            adapter.handle_request(
                                &mut self.provider,
                                &message,
                                &mut session,
                                &mut initialized,
                                &mut configured,
                            )
                        };
                        match command {
                            ServerCommand::Initialized => {
                                connection.write_response(&response)?;
                                connection.write_event("initialized", json!({}))?;
                            }
                            ServerCommand::Launched => {
                                if configured {
                                    let started_successfully = complete_start_response(
                                        response,
                                        &mut session,
                                        &mut connection,
                                        &mut started,
                                    )?;
                                    if started_successfully {
                                        write_pending_breakpoint_events(
                                            &mut adapter,
                                            &mut connection,
                                        )?;
                                    }
                                } else {
                                    pending_start_response = Some(response);
                                }
                            }
                            ServerCommand::Configured => {
                                connection.write_response(&response)?;
                                if let Some(start_response) = pending_start_response.take() {
                                    let started_successfully = complete_start_response(
                                        start_response,
                                        &mut session,
                                        &mut connection,
                                        &mut started,
                                    )?;
                                    if started_successfully {
                                        write_pending_breakpoint_events(
                                            &mut adapter,
                                            &mut connection,
                                        )?;
                                    }
                                }
                            }
                            ServerCommand::Continued => {
                                connection.write_response(&response)?;
                                connection.write_event(
                                    "continued",
                                    json!({"threadId":1,"allThreadsContinued":true}),
                                )?;
                            }
                            ServerCommand::Disconnected => {
                                if let Some(mut start_response) = pending_start_response.take() {
                                    start_response["success"] = json!(false);
                                    start_response["message"] = json!(
                                        "debug session disconnected before configurationDone"
                                    );
                                    if let Some(object) = start_response.as_object_mut() {
                                        object.remove("body");
                                    }
                                    connection.write_response(&start_response)?;
                                }
                                connection.write_response(&response)?;
                                disconnected = true;
                            }
                            ServerCommand::None => connection.write_response(&response)?,
                        }
                    }
                    Ok(Input::Failure(message)) => {
                        connection.write_event(
                        "output",
                        json!({"category":"stderr","output":format!("Ogma DAP protocol error: {message}\n")}),
                    )?;
                        if let Some(active) = session.as_mut() {
                            let _ = active.disconnect(true);
                        }
                        break;
                    }
                    Ok(Input::Eof) => {
                        if let Some(active) = session.as_mut() {
                            let _ = active.disconnect(true);
                        }
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }

                let mut debuggee_ended = false;
                if started && let Some(active) = session.as_mut() {
                    let debugger_active = active
                        .debugger()
                        .backend_capabilities()
                        .get("safeInspection")
                        .copied()
                        .unwrap_or(true);
                    if !event_stream_closed {
                        match active.debugger().recv_event_timeout(Duration::ZERO) {
                            Ok(Some(event)) => {
                                adapter.observe_event(&event);
                                for (name, body) in event_to_dap(event) {
                                    connection.write_event(name, body)?;
                                }
                            }
                            Ok(None) => {}
                            Err(_) => {
                                // The owner-thread sender is dropped when the debugger session ends.
                                event_stream_closed = true;
                            }
                        }
                    }
                    if let Some(exit) = active.take_exit() {
                        if let Some(message) = exit.message {
                            connection.write_event(
                                "output",
                                json!({"category":"stderr","output":format!("{message}\n")}),
                            )?;
                        }
                        connection.write_event("exited", json!({"exitCode":exit.exit_code}))?;
                        connection.write_event("terminated", json!({}))?;
                        debuggee_ended = true;
                    } else if !debugger_active && active.is_finished() {
                        connection.write_event("terminated", json!({}))?;
                        debuggee_ended = true;
                    }
                }
                if debuggee_ended {
                    if let Some(active) = session.as_mut() {
                        let _ = active.disconnect(false);
                    }
                    session.take();
                    adapter.clear_references();
                    adapter.clear_exception();
                    session_ended = true;
                }
            }
            Ok(())
        })();
        if let Some(active) = session.as_mut() {
            let _ = active.disconnect(false);
        }
        result
    }

    /// Serves DAP using process stdin/stdout.
    pub fn serve_stdio(self) -> io::Result<()> {
        self.serve(std::io::stdin(), std::io::stdout())
    }
}

/// Runs a DAP endpoint that attaches to an already-running Ogma interpreter session.
pub fn serve_attached_stdio(
    debugger: DebuggerHandle,
    sources: Vec<DebugSourceFile>,
    source_root: impl Into<PathBuf>,
    cancellation: Option<ogma_embedding::CancellationToken>,
) -> io::Result<()> {
    let session = AttachedDebuggeeSession::new(debugger, sources, source_root, cancellation);
    DapServer::new(AttachedDebuggeeProvider::new(session)).serve_stdio()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServerCommand {
    None,
    Initialized,
    Launched,
    Configured,
    Continued,
    Disconnected,
}

#[derive(Clone, Debug)]
enum VariableReference {
    Scope { frame_id: String, scope_id: String },
    Object { object_id: String },
}

struct Connection<W> {
    writer: W,
    sequence: u64,
}

impl<W: Write> Connection<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            sequence: 1,
        }
    }

    fn write_response(&mut self, response: &Value) -> io::Result<()> {
        let mut response = response.clone();
        response["seq"] = json!(self.sequence);
        self.sequence = self.sequence.saturating_add(1);
        write_message(&mut self.writer, &response)
    }

    fn write_event(&mut self, event: &str, body: Value) -> io::Result<()> {
        let message = json!({
            "seq":self.sequence,
            "type":"event",
            "event":event,
            "body":body
        });
        self.sequence = self.sequence.saturating_add(1);
        write_message(&mut self.writer, &message)
    }
}

fn complete_start_response<W: Write>(
    mut response: Value,
    session: &mut Option<Box<dyn DebuggeeSession>>,
    connection: &mut Connection<W>,
    started: &mut bool,
) -> io::Result<bool> {
    if *started {
        connection.write_response(&response)?;
        return Ok(true);
    }

    let start_result = session
        .as_mut()
        .ok_or_else(|| DapError::new("debug session disappeared before configuration completed"))
        .and_then(|active| active.start());

    match start_result {
        Ok(()) => {
            *started = true;
            connection.write_response(&response)?;
            Ok(true)
        }
        Err(error) => {
            response["success"] = json!(false);
            response["message"] = json!(error.to_string());
            if let Some(object) = response.as_object_mut() {
                object.remove("body");
            }
            if let Some(active) = session.as_mut() {
                let _ = active.disconnect(true);
            }
            session.take();
            connection.write_response(&response)?;
            Ok(false)
        }
    }
}

fn write_pending_breakpoint_events<W: Write>(
    adapter: &mut RequestAdapter,
    connection: &mut Connection<W>,
) -> io::Result<()> {
    for event in std::mem::take(&mut adapter.pending_breakpoint_events) {
        connection.write_event("breakpoint", event)?;
    }
    Ok(())
}

struct RequestAdapter {
    next_reference_id: u64,
    next_breakpoint_id: u64,
    frame_refs: HashMap<u64, String>,
    references: HashMap<u64, VariableReference>,
    breakpoint_ids: BTreeMap<String, i64>,
    source_breakpoints: BTreeMap<String, Vec<Breakpoint>>,
    pending_source_breakpoints: BTreeMap<String, Value>,
    pending_breakpoint_ids: BTreeMap<String, Vec<i64>>,
    pending_breakpoint_events: Vec<Value>,
    next_exception_id: u64,
    last_exception: Option<(u64, ExceptionEvent)>,
}

impl RequestAdapter {
    fn new() -> Self {
        Self {
            next_reference_id: 1,
            next_breakpoint_id: 1,
            frame_refs: HashMap::new(),
            references: HashMap::new(),
            breakpoint_ids: BTreeMap::new(),
            source_breakpoints: BTreeMap::new(),
            pending_source_breakpoints: BTreeMap::new(),
            pending_breakpoint_ids: BTreeMap::new(),
            pending_breakpoint_events: Vec::new(),
            next_exception_id: 1,
            last_exception: None,
        }
    }

    fn next_reference(&mut self) -> u64 {
        let id = self.next_reference_id;
        self.next_reference_id = self.next_reference_id.saturating_add(1);
        id
    }

    fn clear_references(&mut self) {
        self.frame_refs.clear();
        self.references.clear();
    }

    fn observe_event(&mut self, event: &DebuggerEvent) {
        match event {
            DebuggerEvent::Stopped(_) => self.clear_exception(),
            DebuggerEvent::Exception(exception) => {
                let id = self.next_exception_id;
                self.next_exception_id = self.next_exception_id.saturating_add(1);
                self.last_exception = Some((id, exception.clone()));
            }
        }
    }

    fn clear_exception(&mut self) {
        self.last_exception = None;
    }

    fn exception_info(
        &self,
        session: &mut Option<Box<dyn DebuggeeSession>>,
        thread_id: u64,
    ) -> Result<Value, DapError> {
        if thread_id != 1 {
            return Err(DapError::new("unknown Ogma threadId"));
        }
        let active = require_session(session)?;
        let (id, exception) = self
            .last_exception
            .as_ref()
            .ok_or_else(|| DapError::new("there is no active exception stop"))?;

        let stack_trace = active
            .debugger()
            .get_stack()
            .ok()
            .map(|frames| {
                frames
                    .iter()
                    .map(|frame| {
                        let location = frame.location.as_ref();
                        let source = location.and_then(|location| {
                            let source_id = location.source_id.as_ref()?;
                            active
                                .source_files()
                                .iter()
                                .find(|file| &file.source_id == source_id)
                        });
                        let position = location.and_then(|location| location.start);
                        match (source, position) {
                            (Some(source), Some(position)) => format!(
                                "at {} ({}:{}:{})",
                                frame.function_name,
                                active.source_root().join(&source.path).display(),
                                position.line,
                                position.column.saturating_add(1),
                            ),
                            (_, Some(position)) => format!(
                                "at {} ({}:{})",
                                frame.function_name,
                                position.line,
                                position.column.saturating_add(1),
                            ),
                            _ => format!("at {}", frame.function_name),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|value| !value.is_empty());

        let message = exception.value.preview.clone();
        let break_mode = if exception.caught {
            "userUnhandled"
        } else {
            "unhandled"
        };
        let mut details = json!({"message":message});
        if let Some(stack_trace) = stack_trace {
            details["stackTrace"] = json!(stack_trace);
        }

        Ok(json!({
            "exceptionId":format!("ogma-exception-{id}"),
            "description":format!("Ogma exception: {message}"),
            "breakMode":break_mode,
            "details":details
        }))
    }

    fn activate_pending_breakpoints(
        &mut self,
        provider: &mut dyn DebuggeeProvider,
        session: &mut Option<Box<dyn DebuggeeSession>>,
        initialized: &mut bool,
        configured: &mut bool,
    ) {
        let pending = std::mem::take(&mut self.pending_source_breakpoints);
        for (path, arguments) in pending {
            let request = json!({
                "seq":1,
                "type":"request",
                "command":"setBreakpoints",
                "arguments":arguments.clone()
            });
            let (response, _) =
                self.handle_request(provider, &request, session, initialized, configured);
            if response["success"] == true {
                if let Some(breakpoints) = response["body"]["breakpoints"].as_array() {
                    for breakpoint in breakpoints {
                        self.pending_breakpoint_events.push(json!({
                            "reason":"changed",
                            "breakpoint":breakpoint
                        }));
                    }
                }
                continue;
            }

            let ids = self
                .pending_breakpoint_ids
                .remove(&path)
                .unwrap_or_default();
            let message = response["message"]
                .as_str()
                .unwrap_or("source breakpoint could not be resolved after launch");
            let requested = arguments["breakpoints"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            for (index, breakpoint) in requested.iter().enumerate() {
                if let Ok((line, column)) = parse_breakpoint(breakpoint) {
                    let id = ids.get(index).copied().unwrap_or_default();
                    self.pending_breakpoint_events.push(json!({
                        "reason":"changed",
                        "breakpoint":{
                            "id":id,
                            "verified":false,
                            "line":line,
                            "column":column.map(|value| value.saturating_add(1)),
                            "message":message
                        }
                    }));
                }
            }
        }
    }

    fn handle_request(
        &mut self,
        provider: &mut dyn DebuggeeProvider,
        message: &Value,
        session: &mut Option<Box<dyn DebuggeeSession>>,
        initialized: &mut bool,
        configured: &mut bool,
    ) -> (Value, ServerCommand) {
        let seq = message.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let command = message.get("command").and_then(Value::as_str).unwrap_or("");
        let arguments = message
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let result = (|| -> Result<(Value, ServerCommand), DapError> {
            if message.get("type").and_then(Value::as_str) != Some("request") {
                return Err(DapError::new("DAP message type must be request"));
            }
            if seq == 0 {
                return Err(DapError::new("request seq must be a positive integer"));
            }
            if command.is_empty() {
                return Err(DapError::new("request command must be a non-empty string"));
            }
            match command {
                "initialize" => {
                    if *initialized {
                        return Err(DapError::new("initialize may be sent only once"));
                    }
                    *initialized = true;
                    Ok((
                        json!({
                            "supportsConfigurationDoneRequest": true,
                            "supportsFunctionBreakpoints": false,
                            "supportsConditionalBreakpoints": false,
                            "supportsHitConditionalBreakpoints": false,
                            "supportsLogPoints": false,
                            "supportsStepBack": false,
                            "supportsPauseRequest": true,
                            "supportsEvaluateForHovers": false,
                            "supportsExceptionInfoRequest": true,
                            "supportsSetVariable": false,
                            "supportsTerminateRequest": true,
                            "supportsLoadedSourcesRequest": true,
                            "supportsVariablePaging": false,
                            "supportsDelayedStackTraceLoading": false
                        }),
                        // initialized opens the configuration phase. IDE clients may send
                        // launch before or after configurationDone; both orders are supported.
                        ServerCommand::Initialized,
                    ))
                }
                "launch" | "attach" => {
                    if !*initialized {
                        return Err(DapError::new(
                            "initialize must complete before launch or attach",
                        ));
                    }
                    if session.is_some() {
                        return Err(DapError::new(
                            "this DAP connection already owns a debug session",
                        ));
                    }
                    let created = if command == "launch" {
                        provider.launch(&arguments)?
                    } else {
                        provider.attach(&arguments)?
                    };
                    *session = Some(created);
                    self.activate_pending_breakpoints(provider, session, initialized, configured);
                    Ok((json!({}), ServerCommand::Launched))
                }
                "configurationDone" => {
                    if !*initialized {
                        return Err(DapError::new(
                            "initialize must complete before configurationDone",
                        ));
                    }
                    if *configured {
                        return Err(DapError::new("configurationDone was already received"));
                    }
                    *configured = true;
                    Ok((json!({}), ServerCommand::Configured))
                }
                "threads" => {
                    require_session(session)?;
                    Ok((
                        json!({"threads":[{"id":1,"name":"Ogma interpreter"}]}),
                        ServerCommand::None,
                    ))
                }
                "ogma/nativeCapabilities" => {
                    let active = require_session(session)?;
                    let targets = active
                        .debugger()
                        .native_capabilities()
                        .into_iter()
                        .map(|item| {
                            json!({
                                "backend": item.backend,
                                "target_triple": item.target_triple,
                                "native_pause": item.native_pause,
                                "source_breakpoints": item.source_breakpoints,
                                "source_stepping": item.source_stepping,
                                "root_mapped_locals": item.root_mapped_locals,
                                "lexical_scopes": item.lexical_scopes,
                                "inline_frames": item.inline_frames,
                                "tail_call_frames": item.tail_call_frames,
                                "unwind_and_exception_metadata": item.unwind_and_exception_metadata,
                                "separate_postmortem_symbols": item.separate_postmortem_symbols
                            })
                        })
                        .collect::<Vec<_>>();
                    Ok((json!({"targets": targets}), ServerCommand::None))
                }
                "setBreakpoints" => {
                    if !*initialized {
                        return Err(DapError::new(
                            "initialize must complete before setBreakpoints",
                        ));
                    }
                    let source = arguments
                        .get("source")
                        .and_then(Value::as_object)
                        .ok_or_else(|| DapError::new("setBreakpoints requires a source object"))?;
                    let path = source
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|path| !path.is_empty() && path.len() <= 4096)
                        .ok_or_else(|| DapError::new("source.path must contain 1..=4096 bytes"))?;
                    let digest = source_digest(source)?;
                    let requested = arguments
                        .get("breakpoints")
                        .and_then(Value::as_array)
                        .ok_or_else(|| DapError::new("breakpoints must be an array"))?;
                    let parsed = requested
                        .iter()
                        .map(parse_breakpoint)
                        .collect::<Result<Vec<_>, _>>()?;

                    if session.is_none() {
                        let mut entries = Vec::with_capacity(parsed.len());
                        let mut ids = Vec::with_capacity(parsed.len());
                        for (line, column) in parsed {
                            let id = self.next_breakpoint_id as i64;
                            self.next_breakpoint_id = self.next_breakpoint_id.saturating_add(1);
                            ids.push(id);
                            entries.push(json!({
                                "id":id,
                                "verified":false,
                                "line":line,
                                "column":column.map(|value| value.saturating_add(1)),
                                "message":"waiting for launch metadata"
                            }));
                        }
                        self.pending_source_breakpoints
                            .insert(path.to_owned(), Value::Object(arguments.clone()));
                        self.pending_breakpoint_ids.insert(path.to_owned(), ids);
                        return Ok((json!({"breakpoints":entries}), ServerCommand::None));
                    }

                    let active = session
                        .as_mut()
                        .ok_or_else(|| DapError::new("no debug session is attached"))?;
                    let file = resolve_source(active.as_ref(), path)?.clone();
                    // Track DAP-owned breakpoints locally. A CLI launch session may still
                    // be in its startup handshake, when the Runtime owner thread is not
                    // polling the DebuggerHandle command queue.
                    let previous = self
                        .source_breakpoints
                        .get(&file.source_id)
                        .cloned()
                        .unwrap_or_default();
                    let mut created = Vec::with_capacity(parsed.len());
                    for (line, column) in parsed {
                        match active.set_breakpoint(
                            file.source_id.clone(),
                            line,
                            column,
                            digest.clone(),
                        ) {
                            Ok(breakpoint) => created.push(breakpoint),
                            Err(error) => {
                                for item in &created {
                                    let _ = active.remove_breakpoint(&item.id);
                                }
                                return Err(error);
                            }
                        }
                    }
                    let mut removed = Vec::new();
                    for old in &previous {
                        match active.remove_breakpoint(&old.id) {
                            Ok(true) => removed.push(old.clone()),
                            Ok(false) => {
                                for item in &created {
                                    let _ = active.remove_breakpoint(&item.id);
                                }
                                let mut restored_items = Vec::new();
                                for item in &removed {
                                    if let Ok(restored) = active.set_breakpoint(
                                        item.source_id.clone(),
                                        item.line,
                                        item.column,
                                        item.source_sha256.clone(),
                                    ) {
                                        if let Some(dap_id) = self.breakpoint_ids.remove(&item.id) {
                                            self.breakpoint_ids.insert(restored.id.clone(), dap_id);
                                        }
                                        restored_items.push(restored);
                                    }
                                }
                                let removed_ids = removed
                                    .iter()
                                    .map(|item| item.id.as_str())
                                    .collect::<std::collections::HashSet<_>>();
                                let mut remaining = previous
                                    .iter()
                                    .filter(|item| !removed_ids.contains(item.id.as_str()))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                remaining.extend(restored_items);
                                self.source_breakpoints
                                    .insert(file.source_id.clone(), remaining);
                                return Err(DapError::new(
                                    "could not replace an existing source breakpoint",
                                ));
                            }
                            Err(error) => {
                                for item in &created {
                                    let _ = active.remove_breakpoint(&item.id);
                                }
                                let mut restored_items = Vec::new();
                                for item in &removed {
                                    if let Ok(restored) = active.set_breakpoint(
                                        item.source_id.clone(),
                                        item.line,
                                        item.column,
                                        item.source_sha256.clone(),
                                    ) {
                                        if let Some(dap_id) = self.breakpoint_ids.remove(&item.id) {
                                            self.breakpoint_ids.insert(restored.id.clone(), dap_id);
                                        }
                                        restored_items.push(restored);
                                    }
                                }
                                let removed_ids = removed
                                    .iter()
                                    .map(|item| item.id.as_str())
                                    .collect::<std::collections::HashSet<_>>();
                                let mut remaining = previous
                                    .iter()
                                    .filter(|item| !removed_ids.contains(item.id.as_str()))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                remaining.extend(restored_items);
                                self.source_breakpoints
                                    .insert(file.source_id.clone(), remaining);
                                return Err(error);
                            }
                        }
                    }
                    for old in removed {
                        self.breakpoint_ids.remove(&old.id);
                    }
                    self.source_breakpoints
                        .insert(file.source_id.clone(), created.clone());
                    let mut entries = Vec::with_capacity(created.len());
                    let pending_ids = self.pending_breakpoint_ids.remove(path).unwrap_or_default();
                    for (index, item) in created.into_iter().enumerate() {
                        let dap_id = pending_ids.get(index).copied().unwrap_or_else(|| {
                            let id = self.next_breakpoint_id as i64;
                            self.next_breakpoint_id = self.next_breakpoint_id.saturating_add(1);
                            id
                        });
                        self.breakpoint_ids.insert(item.id.clone(), dap_id);
                        entries.push(json!({
                            "id": dap_id,
                            "verified": item.verified,
                            "line": item.line,
                            "column": item.column.map(|value| value.saturating_add(1)),
                            "message": item.message
                        }));
                    }
                    Ok((json!({"breakpoints":entries}), ServerCommand::None))
                }
                "pause" => {
                    require_session(session)?.debugger().request_pause()?;
                    Ok((json!({}), ServerCommand::None))
                }
                "continue" | "next" | "stepIn" | "stepOut" => {
                    let active = require_session(session)?;
                    self.clear_references();
                    self.clear_exception();
                    match command {
                        "continue" => active.debugger().resume()?,
                        "next" => active.debugger().step_over()?,
                        "stepIn" => active.debugger().step_into()?,
                        "stepOut" => active.debugger().step_out()?,
                        _ => unreachable!(),
                    }
                    Ok((
                        json!({"allThreadsContinued":true}),
                        ServerCommand::Continued,
                    ))
                }
                "stackTrace" => {
                    let active = require_session(session)?;
                    let frames = active.debugger().get_stack()?;
                    let start =
                        non_negative_usize(arguments.get("startFrame"), "startFrame")?.unwrap_or(0);
                    let levels = non_negative_usize(arguments.get("levels"), "levels")?
                        .unwrap_or(frames.len());
                    let mut page = Vec::new();
                    for frame in frames.iter().skip(start).take(levels) {
                        let id = self
                            .frame_refs
                            .iter()
                            .find_map(|(id, internal)| (internal == &frame.id).then_some(*id))
                            .unwrap_or_else(|| self.next_reference());
                        self.frame_refs.insert(id, frame.id.clone());
                        page.push(frame_to_dap(active.as_ref(), frame, id));
                    }
                    Ok((
                        json!({"stackFrames":page,"totalFrames":frames.len()}),
                        ServerCommand::None,
                    ))
                }
                "scopes" => {
                    let active = require_session(session)?;
                    let frame_ref = required_u64(&arguments, "frameId")?;
                    let internal =
                        self.frame_refs.get(&frame_ref).cloned().ok_or_else(|| {
                            DapError::new("unknown or expired DAP frame reference")
                        })?;
                    let scopes = active.debugger().get_scopes(internal.clone())?;
                    let mut output = Vec::with_capacity(scopes.len());
                    for scope in scopes {
                        let reference = self.next_reference();
                        self.references.insert(
                            reference,
                            VariableReference::Scope {
                                frame_id: internal.clone(),
                                scope_id: scope.id,
                            },
                        );
                        output.push(json!({
                            "name":scope.name,
                            "variablesReference":reference,
                            "expensive":false
                        }));
                    }
                    Ok((json!({"scopes":output}), ServerCommand::None))
                }
                "variables" => {
                    let active = require_session(session)?;
                    let reference = required_u64(&arguments, "variablesReference")?;
                    let target =
                        self.references.get(&reference).cloned().ok_or_else(|| {
                            DapError::new("unknown or expired variablesReference")
                        })?;
                    let variables = match target {
                        VariableReference::Scope { frame_id, scope_id } => {
                            let values = active.debugger().get_variables(frame_id, scope_id)?;
                            values
                                .iter()
                                .take(MAX_VARIABLES)
                                .map(|item| {
                                    self.variable_to_dap(
                                        active.as_ref(),
                                        &item.name,
                                        &item.value,
                                        !item.mutable,
                                    )
                                })
                                .collect::<Result<Vec<_>, _>>()?
                        }
                        VariableReference::Object { object_id } => {
                            let object =
                                active.debugger().inspect_object(object_id, MAX_VARIABLES)?;
                            object
                                .properties
                                .iter()
                                .map(|item| self.property_to_dap(active.as_ref(), item))
                                .collect::<Result<Vec<_>, _>>()?
                        }
                    };
                    Ok((json!({"variables":variables}), ServerCommand::None))
                }
                "evaluate" => {
                    let active = require_session(session)?;
                    let expression = arguments
                        .get("expression")
                        .and_then(Value::as_str)
                        .ok_or_else(|| DapError::new("evaluate.expression must be a string"))?;
                    if !is_identifier(expression) {
                        return Err(DapError::new(
                            "Ogma DAP evaluate supports one identifier only; arbitrary expressions are not executed",
                        ));
                    }
                    let frame_ref = required_u64(&arguments, "frameId")?;
                    let internal =
                        self.frame_refs.get(&frame_ref).cloned().ok_or_else(|| {
                            DapError::new("unknown or expired DAP frame reference")
                        })?;
                    let value = active
                        .debugger()
                        .evaluate_identifier(internal, expression.to_owned())?;
                    let output =
                        self.value_to_dap(active.as_ref(), expression, &value, false, None)?;
                    Ok((
                        json!({
                            "result":output["value"],
                            "type":output["type"],
                            "variablesReference":output["variablesReference"],
                            "namedVariables":output["namedVariables"]
                        }),
                        ServerCommand::None,
                    ))
                }
                "exceptionInfo" => {
                    let thread_id = required_u64(&arguments, "threadId")?;
                    let body = self.exception_info(session, thread_id)?;
                    Ok((body, ServerCommand::None))
                }
                "loadedSources" => {
                    let active = require_session(session)?;
                    let sources = active
                        .source_files()
                        .iter()
                        .map(|file| source_to_dap(active.as_ref(), file))
                        .collect::<Vec<_>>();
                    Ok((json!({"sources":sources}), ServerCommand::None))
                }
                "setExceptionBreakpoints" => {
                    let filters = arguments
                        .get("filters")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            DapError::new("setExceptionBreakpoints.filters must be an array")
                        })?;
                    if !filters.is_empty() {
                        return Err(DapError::new(
                            "exception filters are not configurable in the current Debugger API",
                        ));
                    }
                    Ok((json!({}), ServerCommand::None))
                }
                "removeBreakpoint" => {
                    let id = required_u64(&arguments, "breakpointId")? as i64;
                    let backend_id = self
                        .breakpoint_ids
                        .iter()
                        .find_map(|(backend, dap)| (*dap == id).then(|| backend.clone()))
                        .ok_or_else(|| DapError::new("unknown or expired breakpointId"))?;
                    let active = require_session(session)?;
                    let removed = active.remove_breakpoint(&backend_id)?;
                    if removed {
                        self.breakpoint_ids.remove(&backend_id);
                        for breakpoints in self.source_breakpoints.values_mut() {
                            breakpoints.retain(|item| item.id != backend_id);
                        }
                    }
                    Ok((json!({"removed":removed}), ServerCommand::None))
                }
                "terminate" => {
                    require_session(session)?.terminate()?;
                    self.clear_references();
                    self.clear_exception();
                    Ok((json!({}), ServerCommand::None))
                }
                "disconnect" => {
                    let terminate = arguments
                        .get("terminateDebuggee")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if let Some(active) = session.as_mut() {
                        active.disconnect(terminate)?;
                    }
                    session.take();
                    self.clear_references();
                    self.clear_exception();
                    Ok((json!({}), ServerCommand::Disconnected))
                }
                other => Err(DapError::new(format!("unsupported DAP command {other:?}"))),
            }
        })();

        let (body, command_status, success, message) = match result {
            Ok((body, status)) => (body, status, true, None),
            Err(error) => (
                json!({}),
                ServerCommand::None,
                false,
                Some(error.to_string()),
            ),
        };
        let mut response = json!({
            "seq":0,
            "type":"response",
            "request_seq":seq,
            "success":success,
            "command":command
        });
        if success {
            response["body"] = body;
        } else {
            response["message"] = json!(message.unwrap_or_else(|| "request failed".to_owned()));
        }
        (response, command_status)
    }

    fn value_to_dap(
        &mut self,
        _active: &dyn DebuggeeSession,
        name: &str,
        value: &DebugValue,
        read_only: bool,
        evaluate_name: Option<&str>,
    ) -> Result<Value, DapError> {
        let reference = if let Some(object_id) = value.object_id.as_deref() {
            let id = self.next_reference();
            self.references.insert(
                id,
                VariableReference::Object {
                    object_id: object_id.to_owned(),
                },
            );
            id
        } else {
            0
        };
        Ok(json!({
            "name":name,
            "value":value.preview,
            "type":value.value_type,
            "evaluateName":evaluate_name.unwrap_or(name),
            "presentationHint":{"attributes":if read_only { vec!["readOnly"] } else { Vec::<&str>::new() }},
            "variablesReference":reference,
            "namedVariables":if reference != 0 { 1 } else { 0 }
        }))
    }

    fn property_to_dap(
        &mut self,
        active: &dyn DebuggeeSession,
        property: &InspectedProperty,
    ) -> Result<Value, DapError> {
        if property.is_accessor {
            return Ok(json!({
                "name":property.name,
                "value":"<accessor; not evaluated>",
                "type":"accessor",
                "evaluateName":property.name,
                "presentationHint":{"attributes":["readOnly"]},
                "variablesReference":0,
                "namedVariables":0
            }));
        }
        self.value_to_dap(
            active,
            &property.name,
            &property.value,
            !property.writable,
            None,
        )
    }

    fn variable_to_dap(
        &mut self,
        active: &dyn DebuggeeSession,
        name: &str,
        value: &DebugValue,
        read_only: bool,
    ) -> Result<Value, DapError> {
        self.value_to_dap(active, name, value, read_only, Some(name))
    }
}

fn require_session(
    session: &mut Option<Box<dyn DebuggeeSession>>,
) -> Result<&mut Box<dyn DebuggeeSession>, DapError> {
    session
        .as_mut()
        .ok_or_else(|| DapError::new("no debug session is attached"))
}

fn parse_breakpoint(item: &Value) -> Result<(u32, Option<u32>), DapError> {
    let object = item
        .as_object()
        .ok_or_else(|| DapError::new("each breakpoint must be an object"))?;
    let line = required_u64(object, "line")?;
    if line == 0 || line > u64::from(u32::MAX) {
        return Err(DapError::new(
            "breakpoint line must be a positive 32-bit integer",
        ));
    }
    let column = match object.get("column") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parsed = value
                .as_u64()
                .ok_or_else(|| DapError::new("breakpoint column must be a non-negative integer"))?;
            if parsed == 0 || parsed > u64::from(u32::MAX) {
                return Err(DapError::new(
                    "DAP breakpoint columns are one-based positive integers",
                ));
            }
            Some((parsed - 1) as u32)
        }
    };
    Ok((line as u32, column))
}

fn source_digest(source: &Map<String, Value>) -> Result<Option<String>, DapError> {
    let Some(checksums) = source.get("checksums") else {
        return Ok(None);
    };
    let checksums = checksums
        .as_array()
        .ok_or_else(|| DapError::new("source.checksums must be an array"))?;
    for item in checksums {
        let item = item
            .as_object()
            .ok_or_else(|| DapError::new("each source checksum must be an object"))?;
        if item.get("algorithm").and_then(Value::as_str) == Some("SHA256") {
            let digest = item
                .get("checksum")
                .and_then(Value::as_str)
                .ok_or_else(|| DapError::new("SHA256 checksum value must be a string"))?;
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(DapError::new(
                    "source SHA256 checksum must contain 64 hexadecimal characters",
                ));
            }
            return Ok(Some(digest.to_ascii_lowercase()));
        }
    }
    Ok(None)
}

fn resolve_source<'a>(
    session: &'a dyn DebuggeeSession,
    requested_path: &str,
) -> Result<&'a DebugSourceFile, DapError> {
    if requested_path.is_empty() || requested_path.len() > 4096 {
        return Err(DapError::new("source.path must contain 1..=4096 bytes"));
    }
    let root = session.source_root();
    let path = Path::new(requested_path);
    let normalized = if path.is_absolute() {
        #[cfg(windows)]
        {
            normalize_windows_absolute_relative_path(path, root)
        }
        #[cfg(not(windows))]
        {
            path.strip_prefix(root)
                .ok()
                .and_then(normalize_relative_path)
        }
    } else {
        normalize_relative_path(path)
    };
    let exact = normalized.as_deref();
    let matches = session
        .source_files()
        .iter()
        .filter(|source| normalize_relative_path(Path::new(&source.path)).as_deref() == exact)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [source] => Ok(*source),
        [] => Err(DapError::new(format!(
            "source path {requested_path:?} is not present in the loaded Debugger API metadata"
        ))),
        _ => Err(DapError::new(format!(
            "source path {requested_path:?} is ambiguous; use a path relative to sourceRoot"
        ))),
    }
}

fn normalize_relative_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_str()?.replace('\\', "/")),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[cfg(windows)]
fn normalize_windows_absolute_path(path: &Path) -> Option<String> {
    let path = path.to_str()?.replace('/', "\\");
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", unc)
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    };
    let normalized = path.trim_end_matches('\\').to_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

#[cfg(windows)]
fn normalize_windows_absolute_relative_path(path: &Path, root: &Path) -> Option<String> {
    let path = normalize_windows_absolute_path(path)?;
    let root = normalize_windows_absolute_path(root)?;
    let relative = path.strip_prefix(&root)?.strip_prefix('\\')?;
    normalize_relative_path(Path::new(relative))
}

fn source_path_for_ide(root: &Path, relative: &str) -> PathBuf {
    let path = root.join(relative);
    #[cfg(windows)]
    {
        let path_text = path.to_string_lossy();
        let normalized = if let Some(unc) = path_text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", unc)
        } else {
            path_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&path_text)
                .to_owned()
        };
        PathBuf::from(normalized)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn source_to_dap(session: &dyn DebuggeeSession, file: &DebugSourceFile) -> Value {
    let path = source_path_for_ide(session.source_root(), &file.path);
    json!({
        "name":Path::new(&file.path).file_name().and_then(|name| name.to_str()).unwrap_or(&file.path),
        "path":path,
        "checksums":file.sha256.as_ref().map(|sha| vec![json!({"algorithm":"SHA256","checksum":sha})]).unwrap_or_default()
    })
}

fn frame_to_dap(session: &dyn DebuggeeSession, frame: &StackFrameSnapshot, dap_id: u64) -> Value {
    let location = frame.location.as_ref();
    let source = location.and_then(|location| {
        let id = location.source_id.as_ref()?;
        session
            .source_files()
            .iter()
            .find(|file| &file.source_id == id)
    });
    let path = source.map(|file| source_path_for_ide(session.source_root(), &file.path));
    let name = source.map(|file| {
        Path::new(&file.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&file.path)
            .to_owned()
    });
    let line = location
        .and_then(|location| location.start)
        .map_or(0, |value| value.line);
    let column = location
        .and_then(|location| location.start)
        .map_or(0, |value| value.column.saturating_add(1));
    json!({
        "id":dap_id,
        "name":frame.function_name,
        "line":line,
        "column":column,
        "source":source.map(|_| json!({"name":name,"path":path})),
        "presentationHint":"normal"
    })
}

fn event_to_dap(event: DebuggerEvent) -> Vec<(&'static str, Value)> {
    match event {
        DebuggerEvent::Stopped(stopped) => vec![("stopped", stopped_to_dap(stopped))],
        DebuggerEvent::Exception(exception) => vec![
            ("stopped", exception_to_stopped(exception.clone())),
            ("output", exception_to_output(exception)),
        ],
    }
}

fn stopped_to_dap(stopped: StoppedEvent) -> Value {
    json!({
        "reason":stopped.reason,
        "threadId":1,
        "allThreadsStopped":true,
        "text":stopped.description,
        "preserveFocusHint":false
    })
}

fn exception_to_stopped(exception: ExceptionEvent) -> Value {
    json!({
        "reason":"exception",
        "threadId":1,
        "allThreadsStopped":true,
        "text":format!("Uncaught interpreter exception: {}", exception.value.preview),
        "preserveFocusHint":false
    })
}

fn exception_to_output(exception: ExceptionEvent) -> Value {
    json!({
        "category":"stderr",
        "output":format!("Ogma exception: {}\n", exception.value.preview)
    })
}

fn non_negative_usize(value: Option<&Value>, name: &str) -> Result<Option<usize>, DapError> {
    match value {
        None => Ok(None),
        Some(value) => {
            let parsed = value
                .as_u64()
                .ok_or_else(|| DapError::new(format!("{name} must be a non-negative integer")))?;
            usize::try_from(parsed)
                .map(Some)
                .map_err(|_| DapError::new(format!("{name} is out of range")))
        }
    }
}

fn required_u64(map: &Map<String, Value>, key: &str) -> Result<u64, DapError> {
    map.get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| DapError::new(format!("{key} must be a positive integer")))
}

fn is_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == '$' || first.is_alphabetic())
        && chars
            .all(|character| character == '_' || character == '$' || character.is_alphanumeric())
}

enum Input {
    Message(Value),
    Failure(String),
    Eof,
}

fn read_loop<R: Read>(reader: R, sender: SyncSender<Input>) {
    let mut reader = BufReader::new(reader);
    loop {
        match read_message(&mut reader) {
            Ok(Some(message)) => {
                if sender.send(Input::Message(message)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let _ = sender.send(Input::Eof);
                return;
            }
            Err(error) => {
                let _ = sender.send(Input::Failure(error.to_string()));
                return;
            }
        }
    }
}

fn read_header_line<R: BufRead>(
    reader: &mut R,
    remaining_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete DAP header line",
            ));
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if line.len().saturating_add(count) > remaining_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DAP header exceeds the size limit",
            ));
        }
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some(line));
        }
    }
}

fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length = None;
    let mut total_header_bytes = 0usize;
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_header_bytes);
        let Some(mut bytes) = read_header_line(reader, remaining)? else {
            if total_header_bytes == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete DAP header",
            ));
        };
        total_header_bytes += bytes.len();
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        let line = std::str::from_utf8(&bytes).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "DAP header is not valid UTF-8")
        })?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "malformed DAP header line")
        })?;
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate Content-Length header",
                ));
            }
            let parsed = value.trim().parse::<usize>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
            })?;
            if parsed == 0 || parsed > MAX_MESSAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "DAP message size is outside the allowed range",
                ));
            }
            content_length = Some(parsed);
        }
    }
    let length = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid DAP JSON payload: {error}"),
        )
    })
}

fn write_message<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outgoing DAP message exceeds the size limit",
        ));
    }
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn content_length_codec_handles_frames_and_rejects_malformed_headers() {
        let payload = br#"{"seq":1,"type":"request","command":"initialize"}"#;
        let framed = format!(
            "Content-Length: {}\r\n\r\n{}",
            payload.len(),
            String::from_utf8_lossy(payload)
        );
        let mut input = Cursor::new(framed.into_bytes());
        let message = read_message(&mut input)
            .expect("well-formed frame")
            .expect("message");
        assert_eq!(message["command"], "initialize");

        for header in [
            "X-Length: 2\r\n\r\n{}",
            "Content-Length: nope\r\n\r\n{}",
            "Content-Length: 1\r\nContent-Length: 1\r\n\r\n{}",
            "Content-Length: 9000000\r\n\r\n",
        ] {
            assert!(
                read_message(&mut Cursor::new(header.as_bytes())).is_err(),
                "{header}"
            );
        }
    }

    #[test]
    fn header_size_is_bounded_before_the_complete_line_is_buffered() {
        let oversized = format!("{}\n\n", "X".repeat(MAX_HEADER_BYTES + 1));
        let error = read_message(&mut Cursor::new(oversized.into_bytes()))
            .expect_err("oversized header must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn attached_termination_requires_a_host_cancellation_token() {
        assert!(request_termination(false, None).is_ok());
        assert!(request_termination(true, None).is_err());

        let cancellation = ogma_embedding::CancellationToken::new();
        assert!(!cancellation.is_cancelled());
        request_termination(true, Some(&cancellation)).expect("request host cancellation");
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn error_messages_are_truncated_on_a_utf8_boundary() {
        let message = format!("{}é", "x".repeat(2047));
        let error = DapError::new(message);
        assert!(error.message().len() <= 2048);
        assert!(error.message().is_char_boundary(error.message().len()));
    }

    #[test]
    fn source_lookup_requires_a_canonical_relative_path_not_a_matching_basename() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let session = TestSession::new(None, disconnected);
        let outside = session
            .source_root()
            .parent()
            .expect("workspace parent")
            .join("outside")
            .join("main.ts");
        let inside = session.source_root().join("main.ts");
        assert!(resolve_source(&session, &outside.to_string_lossy()).is_err());
        assert!(resolve_source(&session, &inside.to_string_lossy()).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn source_lookup_accepts_windows_verbatim_roots_and_case_insensitive_paths() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut session = TestSession::new(None, disconnected);
        std::fs::create_dir_all(session.source_root()).expect("create test source root");
        session.root =
            std::fs::canonicalize(session.source_root()).expect("canonicalize test source root");

        let requested = test_source_path().to_string_lossy().to_lowercase();
        assert!(
            resolve_source(&session, &requested).is_ok(),
            "VS Code path {requested:?} should resolve below canonical root {:?}",
            session.source_root()
        );

        let dap_source = source_to_dap(&session, &session.sources[0]);
        let dap_path = dap_source["path"]
            .as_str()
            .expect("DAP source path is a string");
        assert!(
            !dap_path.starts_with(r"\\?\"),
            "DAP source paths must not expose Windows verbatim prefixes: {dap_path}"
        );
    }

    #[test]
    fn source_paths_are_normalized_without_parent_traversal() {
        assert_eq!(
            normalize_relative_path(Path::new("./src\\main.ts")).as_deref(),
            Some("src/main.ts")
        );
        assert_eq!(normalize_relative_path(Path::new("../main.ts")), None);
        assert_eq!(normalize_relative_path(Path::new("/etc/passwd")), None);
    }

    #[test]
    fn identifier_filter_does_not_admit_expressions() {
        assert!(is_identifier("answer"));
        assert!(is_identifier("_value$1"));
        assert!(!is_identifier("answer + 1"));
        assert!(!is_identifier("new Function"));
        assert!(!is_identifier("1answer"));
    }

    #[test]
    fn accessor_variables_never_allocate_dap_object_references() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let session = TestSession::new(None, disconnected);
        let mut adapter = RequestAdapter::new();
        let property = InspectedProperty {
            name: "dangerous".to_owned(),
            value: DebugValue {
                value_type: "object".to_owned(),
                preview: "<accessor>".to_owned(),
                object_id: Some("object-1".to_owned()),
                availability: "available".to_owned(),
                truncated: false,
            },
            enumerable: true,
            writable: false,
            configurable: true,
            is_accessor: true,
        };
        let output = adapter
            .property_to_dap(&session, &property)
            .expect("accessor snapshot");
        assert_eq!(output["variablesReference"], 0);
        assert_eq!(output["value"], "<accessor; not evaluated>");
        assert!(adapter.references.is_empty());
    }

    #[test]
    fn dap_columns_are_translated_between_one_based_wire_and_zero_based_debugger() {
        let (line, column) =
            parse_breakpoint(&json!({"line":3,"column":4})).expect("valid breakpoint");
        assert_eq!((line, column), (3, Some(3)));
        assert!(parse_breakpoint(&json!({"line":0})).is_err());
        assert!(parse_breakpoint(&json!({"line":3,"column":0})).is_err());
    }
    use ogma_embedding::{
        CodeGeneration, DebugValue, ExceptionEvent, InspectedObject, ScopeSnapshot, SourceLocation,
        SourcePosition, StackFrameSnapshot, VariableSnapshot,
    };
    use std::collections::BTreeMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    fn request(seq: u64, command: &str, arguments: Value) -> Value {
        json!({
            "seq":seq,
            "type":"request",
            "command":command,
            "arguments":arguments
        })
    }

    fn test_source_root() -> PathBuf {
        std::env::temp_dir().join("ogma-dap-workspace").join("src")
    }

    fn test_source_path() -> PathBuf {
        test_source_root().join("main.ts")
    }

    fn sample_value() -> DebugValue {
        DebugValue {
            value_type: "number".to_owned(),
            preview: "42".to_owned(),
            object_id: None,
            availability: "available".to_owned(),
            truncated: false,
        }
    }

    struct TestPort {
        breakpoints: Mutex<Vec<Breakpoint>>,
        next_breakpoint: Mutex<u64>,
        event: Arc<Mutex<Option<DebuggerEvent>>>,
        detached: Arc<AtomicBool>,
        stack_override: Option<Vec<StackFrameSnapshot>>,
    }

    impl TestPort {
        fn new(event: Arc<Mutex<Option<DebuggerEvent>>>, detached: Arc<AtomicBool>) -> Self {
            Self {
                breakpoints: Mutex::new(Vec::new()),
                next_breakpoint: Mutex::new(1),
                event,
                detached,
                stack_override: None,
            }
        }
    }

    impl DebuggerPort for TestPort {
        fn backend_name(&self) -> &'static str {
            "test"
        }
        fn backend_capabilities(&self) -> BTreeMap<String, bool> {
            BTreeMap::from([
                ("safeInspection".to_owned(), true),
                ("executionFinished".to_owned(), false),
            ])
        }
        fn native_capabilities(&self) -> Vec<ogma_embedding::NativeDebugTargetCapabilities> {
            vec![
                ogma_embedding::NativeDebugTargetCapabilities {
                    backend: "test-native-backend".to_owned(),
                    target_triple: "test-target".to_owned(),
                    native_pause: true,
                    source_breakpoints: true,
                    source_stepping: true,
                    root_mapped_locals: false,
                    lexical_scopes: false,
                    inline_frames: false,
                    tail_call_frames: false,
                    unwind_and_exception_metadata: false,
                    separate_postmortem_symbols: false,
                },
                ogma_embedding::NativeDebugTargetCapabilities {
                    backend: "llvm".to_owned(),
                    target_triple: "test-target".to_owned(),
                    native_pause: true,
                    source_breakpoints: false,
                    source_stepping: false,
                    root_mapped_locals: false,
                    lexical_scopes: false,
                    inline_frames: false,
                    tail_call_frames: false,
                    unwind_and_exception_metadata: false,
                    separate_postmortem_symbols: true,
                },
            ]
        }
        fn session_id(&self) -> &str {
            "test-session"
        }
        fn set_breakpoint(
            &self,
            source_id: String,
            line: u32,
            column: Option<u32>,
            sha256: Option<String>,
            code_generation: Option<CodeGeneration>,
        ) -> Result<Breakpoint, ogma_embedding::DebuggerError> {
            let mut next = self.next_breakpoint.lock().expect("breakpoint id lock");
            let item = Breakpoint {
                id: format!("bp-{}", *next),
                source_id,
                source_sha256: sha256,
                code_generation,
                line,
                column,
                verified: true,
                message: None,
            };
            *next += 1;
            self.breakpoints
                .lock()
                .expect("breakpoint lock")
                .push(item.clone());
            Ok(item)
        }
        fn remove_breakpoint(&self, id: String) -> Result<bool, ogma_embedding::DebuggerError> {
            let mut items = self.breakpoints.lock().expect("breakpoint lock");
            let old = items.len();
            items.retain(|item| item.id != id);
            Ok(items.len() != old)
        }
        fn list_breakpoints(&self) -> Result<Vec<Breakpoint>, ogma_embedding::DebuggerError> {
            Ok(self.breakpoints.lock().expect("breakpoint lock").clone())
        }
        fn request_pause(&self) -> Result<(), ogma_embedding::DebuggerError> {
            Ok(())
        }
        fn resume(&self) -> Result<(), ogma_embedding::DebuggerError> {
            Ok(())
        }
        fn step_into(&self) -> Result<(), ogma_embedding::DebuggerError> {
            Ok(())
        }
        fn step_over(&self) -> Result<(), ogma_embedding::DebuggerError> {
            Ok(())
        }
        fn step_out(&self) -> Result<(), ogma_embedding::DebuggerError> {
            Ok(())
        }
        fn get_stack(&self) -> Result<Vec<StackFrameSnapshot>, ogma_embedding::DebuggerError> {
            if let Some(frames) = &self.stack_override {
                return Ok(frames.clone());
            }
            Ok(vec![StackFrameSnapshot {
                id: "frame-internal".to_owned(),
                function_id: "function-1".to_owned(),
                function_name: "main".to_owned(),
                code_generation: CodeGeneration {
                    id: "generation-1".to_owned(),
                    version: "1".to_owned(),
                },
                location: Some(SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some("source-1".to_owned()),
                    source_path: Some("main.ts".to_owned()),
                    source_language: Some("typescript".to_owned()),
                    source_sha256: None,
                    start: Some(SourcePosition { line: 4, column: 2 }),
                    end: Some(SourcePosition { line: 4, column: 8 }),
                    reason: None,
                    scope_id: Some("scope-internal".to_owned()),
                    binding_ids: vec!["answer-binding".to_owned()],
                    inline_chain: Vec::new(),
                }),
                scope_ids: vec!["scope-internal".to_owned()],
                backend: "test".to_owned(),
            }])
        }
        fn get_scopes(
            &self,
            _frame_id: String,
        ) -> Result<Vec<ScopeSnapshot>, ogma_embedding::DebuggerError> {
            Ok(vec![ScopeSnapshot {
                id: "scope-internal".to_owned(),
                name: "Local".to_owned(),
                parent_id: None,
                source_location: None,
                variables: Vec::new(),
            }])
        }
        fn get_variables(
            &self,
            _frame_id: String,
            _scope_id: String,
        ) -> Result<Vec<VariableSnapshot>, ogma_embedding::DebuggerError> {
            Ok(vec![VariableSnapshot {
                binding_id: "answer-binding".to_owned(),
                name: "answer".to_owned(),
                mutable: false,
                availability: "available".to_owned(),
                value: sample_value(),
            }])
        }
        fn evaluate_identifier(
            &self,
            _frame_id: String,
            _identifier: String,
        ) -> Result<DebugValue, ogma_embedding::DebuggerError> {
            Ok(sample_value())
        }
        fn inspect_object(
            &self,
            object_id: String,
            _limit: usize,
        ) -> Result<InspectedObject, ogma_embedding::DebuggerError> {
            Ok(InspectedObject {
                object_id,
                is_proxy: false,
                properties: Vec::new(),
                truncated: false,
            })
        }
        fn event_message(&self) -> Result<Option<DebuggerEvent>, ogma_embedding::DebuggerError> {
            Ok(self.event.lock().expect("event lock").clone())
        }
        fn recv_event_timeout(
            &self,
            _timeout: Duration,
        ) -> Result<Option<DebuggerEvent>, ogma_embedding::DebuggerError> {
            Ok(self.event.lock().expect("event lock").take())
        }
        fn detach(&self) -> Result<(), ogma_embedding::DebuggerError> {
            self.detached.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct TestSession {
        port: TestPort,
        event_slot: Arc<Mutex<Option<DebuggerEvent>>>,
        sources: Vec<DebugSourceFile>,
        root: PathBuf,
        disconnected: Arc<AtomicBool>,
        termination_requested: Arc<AtomicBool>,
        fail_start: bool,
        started: bool,
        exit: Option<DebuggeeExit>,
    }

    impl TestSession {
        fn new(event: Option<DebuggerEvent>, disconnected: Arc<AtomicBool>) -> Self {
            let event_slot = Arc::new(Mutex::new(event));
            Self {
                port: TestPort::new(Arc::clone(&event_slot), Arc::clone(&disconnected)),
                event_slot,
                sources: vec![DebugSourceFile {
                    source_id: "source-1".to_owned(),
                    path: "main.ts".to_owned(),
                    language: "typescript".to_owned(),
                    sha256: None,
                }],
                root: test_source_root(),
                disconnected,
                termination_requested: Arc::new(AtomicBool::new(false)),
                fail_start: false,
                started: false,
                exit: None,
            }
        }
    }

    impl DebuggeeSession for TestSession {
        fn debugger(&self) -> &dyn DebuggerPort {
            &self.port
        }
        fn source_files(&self) -> &[DebugSourceFile] {
            &self.sources
        }
        fn source_root(&self) -> &Path {
            &self.root
        }
        fn set_breakpoint(
            &mut self,
            source_id: String,
            line: u32,
            column: Option<u32>,
            sha256: Option<String>,
        ) -> Result<Breakpoint, DapError> {
            self.port
                .set_breakpoint(source_id, line, column, sha256, None)
                .map_err(Into::into)
        }
        fn remove_breakpoint(&mut self, id: &str) -> Result<bool, DapError> {
            self.port
                .remove_breakpoint(id.to_owned())
                .map_err(Into::into)
        }
        fn start(&mut self) -> Result<(), DapError> {
            if self.fail_start {
                Err(DapError::new("test session start failed"))
            } else {
                self.started = true;
                Ok(())
            }
        }
        fn disconnect(&mut self, _terminate_debuggee: bool) -> Result<(), DapError> {
            self.disconnected.store(true, Ordering::Release);
            self.port.detach().map_err(Into::into)
        }
        fn terminate(&mut self) -> Result<(), DapError> {
            self.termination_requested.store(true, Ordering::Release);
            Ok(())
        }
        fn take_exit(&mut self) -> Option<DebuggeeExit> {
            if self.started { self.exit.take() } else { None }
        }
    }

    struct TestProvider {
        session: Option<TestSession>,
    }

    impl DebuggeeProvider for TestProvider {
        fn launch(
            &mut self,
            _arguments: &Map<String, Value>,
        ) -> Result<Box<dyn DebuggeeSession>, DapError> {
            self.session
                .take()
                .map(|session| Box::new(session) as Box<dyn DebuggeeSession>)
                .ok_or_else(|| DapError::new("test session already consumed"))
        }
        fn attach(
            &mut self,
            _arguments: &Map<String, Value>,
        ) -> Result<Box<dyn DebuggeeSession>, DapError> {
            self.launch(_arguments)
        }
    }

    #[test]
    fn dap_stack_trace_preserves_native_host_and_interpreter_frame_order_and_sources() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut session = TestSession::new(None, Arc::clone(&disconnected));
        let location = |line| SourceLocation {
            origin: "user".to_owned(),
            source_id: Some("source-1".to_owned()),
            source_path: Some("main.ts".to_owned()),
            source_language: Some("typescript".to_owned()),
            source_sha256: None,
            start: Some(SourcePosition { line, column: 1 }),
            end: Some(SourcePosition { line, column: 8 }),
            reason: None,
            scope_id: None,
            binding_ids: Vec::new(),
            inline_chain: Vec::new(),
        };
        session.port.stack_override = Some(vec![
            StackFrameSnapshot {
                id: "native-frame-3".to_owned(),
                function_id: "native:26113".to_owned(),
                function_name: "native_worker".to_owned(),
                code_generation: CodeGeneration {
                    id: "native-test-generation".to_owned(),
                    version: "1".to_owned(),
                },
                location: Some(location(12)),
                scope_ids: vec!["native-locals".to_owned()],
                backend: "test-native".to_owned(),
            },
            StackFrameSnapshot {
                id: "host-frame-2".to_owned(),
                function_id: "host:26113".to_owned(),
                function_name: "ogma.native.reenter".to_owned(),
                code_generation: CodeGeneration {
                    id: "host-callback".to_owned(),
                    version: "1".to_owned(),
                },
                location: Some(location(8)),
                scope_ids: Vec::new(),
                backend: "host-callback".to_owned(),
            },
            StackFrameSnapshot {
                id: "frame-1".to_owned(),
                function_id: "function-1".to_owned(),
                function_name: "main".to_owned(),
                code_generation: CodeGeneration {
                    id: "interpreter-generation".to_owned(),
                    version: "1".to_owned(),
                },
                location: Some(location(4)),
                scope_ids: vec!["scope-internal".to_owned()],
                backend: "interpreter".to_owned(),
            },
        ]);
        let mut provider = TestProvider {
            session: Some(session),
        };
        let mut adapter = RequestAdapter::new();
        let mut active = None;
        let mut initialized = false;
        let mut configured = false;

        let (initialized_response, _) = adapter.handle_request(
            &mut provider,
            &request(1, "initialize", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(initialized_response["success"], true);
        let (launch_response, _) = adapter.handle_request(
            &mut provider,
            &request(2, "attach", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(launch_response["success"], true);

        let (stack_response, _) = adapter.handle_request(
            &mut provider,
            &request(3, "stackTrace", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        let frames = stack_response["body"]["stackFrames"]
            .as_array()
            .expect("mixed DAP stack frames");
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["name"], "native_worker");
        assert_eq!(frames[0]["line"], 12);
        assert_eq!(frames[0]["column"], 2);
        assert_eq!(frames[1]["name"], "ogma.native.reenter");
        assert_eq!(frames[1]["line"], 8);
        assert_eq!(frames[2]["name"], "main");
        assert_eq!(frames[2]["line"], 4);
        assert_eq!(frames[0]["source"]["name"], "main.ts");
        assert_eq!(frames[1]["source"]["name"], "main.ts");
        assert_eq!(frames[2]["source"]["name"], "main.ts");

        let native_dap_id = frames[0]["id"].as_u64().expect("native frame ID");
        let (scopes_response, _) = adapter.handle_request(
            &mut provider,
            &request(4, "scopes", json!({"frameId":native_dap_id})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(scopes_response["success"], true);
        assert_eq!(scopes_response["body"]["scopes"][0]["name"], "Local");
    }

    #[test]
    fn adapter_maps_breakpoints_stack_scopes_variables_and_identifier_evaluate() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let session = TestSession::new(None, Arc::clone(&disconnected));
        let mut provider = TestProvider {
            session: Some(session),
        };
        let mut adapter = RequestAdapter::new();
        let mut active = None;
        let mut initialized = false;
        let mut configured = false;

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(1, "initialize", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(response["body"]["supportsConfigurationDoneRequest"], true);
        assert!(
            response["body"].get("capabilities").is_none(),
            "DAP InitializeResponse exposes capabilities directly in its body"
        );
        assert_eq!(
            status,
            ServerCommand::Initialized,
            "initialized is emitted immediately after initialize completes"
        );

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(2, "setExceptionBreakpoints", json!({"filters":[]})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(
            status,
            ServerCommand::None,
            "empty exception breakpoint configuration is accepted before launch"
        );

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(
                3,
                "setBreakpoints",
                json!({
                    "source":{"path":test_source_path().to_string_lossy().into_owned()},
                    "breakpoints":[{"line":4,"column":3}]
                }),
            ),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["body"]["breakpoints"][0]["verified"], false);
        assert_eq!(response["body"]["breakpoints"][0]["line"], 4);
        assert_eq!(response["body"]["breakpoints"][0]["column"], 3);
        let provisional_id = response["body"]["breakpoints"][0]["id"]
            .as_i64()
            .expect("provisional DAP breakpoint id");

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(3, "configurationDone", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::Configured);
        assert!(
            active.is_none(),
            "configurationDone must not start a missing session"
        );

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(4, "launch", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::Launched);
        let (native_capabilities, native_status) = adapter.handle_request(
            &mut provider,
            &request(40, "ogma/nativeCapabilities", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(native_status, ServerCommand::None);
        assert_eq!(native_capabilities["success"], true);
        assert_eq!(
            native_capabilities["body"]["targets"][0]["backend"],
            "test-native-backend"
        );
        assert_eq!(
            native_capabilities["body"]["targets"][0]["lexical_scopes"], false,
            "DAP must expose unsupported native features rather than infer them"
        );
        assert_eq!(native_capabilities["body"]["targets"][1]["backend"], "llvm");
        assert_eq!(
            native_capabilities["body"]["targets"][1]["native_pause"],
            true
        );
        assert_eq!(
            native_capabilities["body"]["targets"][1]["source_breakpoints"],
            false
        );
        assert_eq!(
            native_capabilities["body"]["targets"][1]["source_stepping"], false,
            "unresolved LLVM line-table addresses must not be promoted to source control"
        );
        assert_eq!(adapter.pending_breakpoint_events.len(), 1);
        assert_eq!(
            adapter.pending_breakpoint_events[0]["breakpoint"]["id"], provisional_id,
            "verified breakpoint event preserves the provisional DAP identity"
        );
        assert_eq!(
            adapter.pending_breakpoint_events[0]["breakpoint"]["verified"],
            true
        );
        assert_eq!(
            adapter.pending_breakpoint_events[0]["breakpoint"]["line"],
            4
        );
        assert_eq!(
            adapter.pending_breakpoint_events[0]["breakpoint"]["column"],
            3
        );

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(5, "stackTrace", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        let frame_id = response["body"]["stackFrames"][0]["id"]
            .as_u64()
            .expect("DAP frame id");
        assert_eq!(response["body"]["stackFrames"][0]["line"], 4);
        assert_eq!(response["body"]["stackFrames"][0]["column"], 3);
        assert_eq!(
            response["body"]["stackFrames"][0]["source"]["path"],
            test_source_path().to_string_lossy().as_ref()
        );
        let (second_stack, _) = adapter.handle_request(
            &mut provider,
            &request(50, "stackTrace", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(
            second_stack["body"]["stackFrames"][0]["id"], frame_id,
            "repeated stackTrace requests preserve frame ids for the current stop"
        );

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(6, "scopes", json!({"frameId":frame_id})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        let variables_reference = response["body"]["scopes"][0]["variablesReference"]
            .as_u64()
            .expect("scope reference");
        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(
                7,
                "variables",
                json!({"variablesReference":variables_reference}),
            ),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["body"]["variables"][0]["name"], "answer");
        assert_eq!(response["body"]["variables"][0]["value"], "42");

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(
                8,
                "evaluate",
                json!({"frameId":frame_id,"expression":"answer"}),
            ),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["body"]["result"], "42");
        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(
                9,
                "evaluate",
                json!({"frameId":frame_id,"expression":"answer + 1"}),
            ),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], false);

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(
                10,
                "setBreakpoints",
                json!({
                    "source":{"path":test_source_path().to_string_lossy().into_owned()},
                    "breakpoints":[]
                }),
            ),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert!(
            response["body"]["breakpoints"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            active
                .as_ref()
                .expect("launched test session")
                .debugger()
                .list_breakpoints()
                .expect("list remaining breakpoints")
                .is_empty()
        );

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(11, "continue", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::Continued);
        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(12, "scopes", json!({"frameId":frame_id})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], false);

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(13, "disconnect", json!({"terminateDebuggee":false})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::Disconnected);
        assert!(disconnected.load(Ordering::Acquire));
    }

    struct ChannelReader {
        receiver: mpsc::Receiver<Vec<u8>>,
        pending: Cursor<Vec<u8>>,
    }

    impl ChannelReader {
        fn new(receiver: mpsc::Receiver<Vec<u8>>) -> Self {
            Self {
                receiver,
                pending: Cursor::new(Vec::new()),
            }
        }
    }

    impl Read for ChannelReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            loop {
                let read = self.pending.read(buffer)?;
                if read != 0 {
                    return Ok(read);
                }
                match self.receiver.recv() {
                    Ok(chunk) => self.pending = Cursor::new(chunk),
                    Err(_) => return Ok(0),
                }
            }
        }
    }

    struct NotifyingWriter {
        output: Arc<Mutex<Vec<u8>>>,
        configured: Option<mpsc::SyncSender<()>>,
        stopped: Option<mpsc::SyncSender<()>>,
    }

    impl Write for NotifyingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output
                .lock()
                .expect("shared DAP output lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let output = self.output.lock().expect("shared DAP output lock");
            let output = String::from_utf8_lossy(&output);
            if self.configured.is_some()
                && output.contains("\"request_seq\":4")
                && output.contains("\"command\":\"configurationDone\"")
            {
                let _ = self.configured.take().expect("configured signal").send(());
            }
            if self.stopped.is_some() && output.contains("\"event\":\"stopped\"") {
                let _ = self.stopped.take().expect("stopped signal").send(());
            }
            Ok(())
        }
    }

    #[test]
    fn server_delivers_events_while_the_client_is_idle_and_accepts_shutdown() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let session = TestSession::new(None, Arc::clone(&disconnected));
        let event_slot = Arc::clone(&session.event_slot);
        let provider = TestProvider {
            session: Some(session),
        };

        let (input_sender, input_receiver) = mpsc::channel();
        let mut initial_requests = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(2, "launch", json!({})),
            request(
                3,
                "setBreakpoints",
                json!({
                    "source":{"path":test_source_path().to_string_lossy().into_owned()},
                    "breakpoints":[{"line":4,"column":3}]
                }),
            ),
            request(4, "configurationDone", json!({})),
        ] {
            write_message(&mut initial_requests, &message).expect("encode initial DAP request");
        }
        input_sender
            .send(initial_requests)
            .expect("send initialize/launch/breakpoints/configurationDone");

        let output = Arc::new(Mutex::new(Vec::new()));
        let (configured_sender, configured_receiver) = mpsc::sync_channel(1);
        let (stopped_sender, stopped_receiver) = mpsc::sync_channel(1);
        let writer = NotifyingWriter {
            output: Arc::clone(&output),
            configured: Some(configured_sender),
            stopped: Some(stopped_sender),
        };

        let client = thread::spawn(move || {
            configured_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("server completed the launch handshake");
            thread::sleep(Duration::from_millis(25));
            *event_slot.lock().expect("debugger event lock") =
                Some(DebuggerEvent::Stopped(StoppedEvent {
                    reason: "breakpoint".to_owned(),
                    frame_id: "frame-internal".to_owned(),
                    location: None,
                    description: None,
                }));
            stopped_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("asynchronous stopped event reached the client");

            let mut disconnect = Vec::new();
            write_message(
                &mut disconnect,
                &request(5, "disconnect", json!({"terminateDebuggee":false})),
            )
            .expect("encode client shutdown");
            input_sender
                .send(disconnect)
                .expect("send disconnect after asynchronous event");
        });

        DapServer::new(provider)
            .serve(ChannelReader::new(input_receiver), writer)
            .expect("serve idle DAP client");
        client.join().expect("join asynchronous client");

        let output = output.lock().expect("shared DAP output lock").clone();
        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }
        let initialize_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "initialize"
                    && message["request_seq"] == 1
            })
            .expect("initialize response");
        let initialized_events = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message["type"] == "event" && message["event"] == "initialized")
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(
            initialized_events.len(),
            1,
            "one initialized event per launch"
        );
        let breakpoints_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "setBreakpoints"
                    && message["request_seq"] == 3
                    && message["success"] == true
            })
            .expect("breakpoints response");
        let configuration_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "configurationDone"
                    && message["request_seq"] == 4
                    && message["success"] == true
            })
            .expect("configurationDone response");
        let launch_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "launch"
                    && message["request_seq"] == 2
                    && message["success"] == true
            })
            .expect("successful launch response");
        assert_eq!(
            messages[breakpoints_response]["body"]["breakpoints"][0]["verified"], true,
            "VS Code must receive an immediately verified breakpoint after launch metadata is loaded"
        );
        assert!(
            initialize_response < initialized_events[0]
                && initialized_events[0] < breakpoints_response
                && breakpoints_response < configuration_response
                && configuration_response < launch_response,
            "launch response must remain pending until VS Code completes configuration: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message["type"] == "event"
                    && message["event"] == "stopped"
                    && message["body"]["reason"] == "breakpoint"
            }),
            "event emitted while no client request was pending: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message["type"] == "response"
                    && message["command"] == "disconnect"
                    && message["success"] == true
            }),
            "client shutdown received a successful response: {messages:?}"
        );
        assert!(disconnected.load(Ordering::Acquire));
    }

    #[test]
    fn prelaunch_breakpoints_are_verified_after_configuration_and_launch_response() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let provider = TestProvider {
            session: Some(TestSession::new(None, Arc::clone(&disconnected))),
        };
        let mut input = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(
                2,
                "setBreakpoints",
                json!({
                    "source":{"path":test_source_path().to_string_lossy().into_owned()},
                    "breakpoints":[{"line":4,"column":3}]
                }),
            ),
            request(3, "configurationDone", json!({})),
            request(4, "launch", json!({})),
            request(5, "disconnect", json!({"terminateDebuggee":false})),
        ] {
            write_message(&mut input, &message).expect("encode DAP request");
        }

        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve DAP client that configures before launch");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }
        let breakpoint_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "setBreakpoints"
                    && message["request_seq"] == 2
            })
            .expect("provisional breakpoint response");
        let provisional = &messages[breakpoint_response]["body"]["breakpoints"][0];
        assert_eq!(provisional["verified"], false);
        let configuration_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "configurationDone"
                    && message["request_seq"] == 3
            })
            .expect("configurationDone response");
        let launch_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "launch"
                    && message["request_seq"] == 4
                    && message["success"] == true
            })
            .expect("launch response");
        let changed_breakpoint = messages
            .iter()
            .position(|message| {
                message["type"] == "event"
                    && message["event"] == "breakpoint"
                    && message["body"]["breakpoint"]["verified"] == true
            })
            .expect("breakpoint changed event");
        assert_eq!(
            messages[changed_breakpoint]["body"]["breakpoint"]["id"], provisional["id"],
            "the verified breakpoint event must preserve the provisional ID"
        );
        assert!(
            breakpoint_response < configuration_response
                && configuration_response < launch_response
                && launch_response < changed_breakpoint,
            "the alternate configuration-first launch order must be reflected on the DAP wire: {messages:?}"
        );
        assert!(disconnected.load(Ordering::Acquire));
    }

    #[test]
    fn attach_waits_for_configuration_before_forwarding_existing_stop_events() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let stopped_event = DebuggerEvent::Stopped(StoppedEvent {
            reason: "breakpoint".to_owned(),
            frame_id: "frame-internal".to_owned(),
            location: None,
            description: None,
        });
        let provider = TestProvider {
            session: Some(TestSession::new(
                Some(stopped_event),
                Arc::clone(&disconnected),
            )),
        };
        let mut input = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(2, "attach", json!({})),
            request(3, "configurationDone", json!({})),
            request(4, "disconnect", json!({"terminateDebuggee":false})),
        ] {
            write_message(&mut input, &message).expect("encode DAP request");
        }

        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve attached debuggee");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }

        let configuration_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "configurationDone"
                    && message["request_seq"] == 3
                    && message["success"] == true
            })
            .expect("configurationDone response");
        let attach_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "attach"
                    && message["request_seq"] == 2
                    && message["success"] == true
            })
            .expect("attach response");
        let stopped_event = messages
            .iter()
            .position(|message| {
                message["type"] == "event"
                    && message["event"] == "stopped"
                    && message["body"]["reason"] == "breakpoint"
            })
            .expect("existing stopped event");
        assert!(
            configuration_response < attach_response && attach_response < stopped_event,
            "an already-stopped attached debuggee must not emit its stop before DAP configuration completes: {messages:?}"
        );
        assert!(disconnected.load(Ordering::Acquire));
    }

    #[test]
    fn debuggee_exit_keeps_transport_open_until_client_disconnects() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut session = TestSession::new(None, Arc::clone(&disconnected));
        session.exit = Some(DebuggeeExit {
            exit_code: 0,
            message: None,
        });
        let provider = TestProvider {
            session: Some(session),
        };

        let mut input = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(2, "launch", json!({})),
            request(3, "configurationDone", json!({})),
            request(4, "disconnect", json!({"terminateDebuggee":false})),
        ] {
            write_message(&mut input, &message).expect("encode DAP request");
        }

        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve DAP session through client disconnect");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }

        let configuration_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "configurationDone"
                    && message["request_seq"] == 3
                    && message["success"] == true
            })
            .expect("configurationDone response");
        let launch_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "launch"
                    && message["request_seq"] == 2
                    && message["success"] == true
            })
            .expect("launch response");
        let exited_event = messages
            .iter()
            .position(|message| {
                message["type"] == "event"
                    && message["event"] == "exited"
                    && message["body"]["exitCode"] == 0
            })
            .expect("debuggee exited event");
        let terminated_event = messages
            .iter()
            .position(|message| message["type"] == "event" && message["event"] == "terminated")
            .expect("terminated event");
        let disconnect_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "disconnect"
                    && message["request_seq"] == 4
                    && message["success"] == true
            })
            .expect("client disconnect response");

        assert!(
            configuration_response < launch_response
                && launch_response < exited_event
                && exited_event < terminated_event
                && terminated_event < disconnect_response,
            "the adapter must keep the DAP transport alive through the client's disconnect: {messages:?}"
        );
        assert!(
            disconnected.load(Ordering::Acquire),
            "the completed debug session must release its debugger controller"
        );
    }

    #[test]
    fn failed_start_reports_termination_after_configuration_done() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut session = TestSession::new(None, Arc::clone(&disconnected));
        session.fail_start = true;
        let provider = TestProvider {
            session: Some(session),
        };

        let mut input = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(2, "configurationDone", json!({})),
            request(3, "launch", json!({})),
        ] {
            write_message(&mut input, &message).expect("encode DAP request");
        }

        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve DAP session with a failing start");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }

        let launch_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "launch"
                    && message["request_seq"] == 3
                    && message["success"] == false
            })
            .expect("failed launch acknowledgement");
        let configuration_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "configurationDone"
                    && message["request_seq"] == 2
                    && message["success"] == true
            })
            .expect("configurationDone acknowledgement");
        assert_eq!(
            messages[launch_response]["message"],
            "test session start failed"
        );
        assert!(
            configuration_response < launch_response,
            "a failed launch response must follow the configurationDone acknowledgement: {messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|message| { message["type"] == "event" && message["event"] == "stopped" }),
            "a debuggee that failed to start must never report a stopped event"
        );
        assert!(
            disconnected.load(Ordering::Acquire),
            "failed debuggee startup must release the session"
        );
    }

    #[test]
    fn disconnect_before_configuration_done_completes_the_pending_launch_request() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let provider = TestProvider {
            session: Some(TestSession::new(None, Arc::clone(&disconnected))),
        };
        let mut input = Vec::new();
        for message in [
            request(1, "initialize", json!({})),
            request(2, "launch", json!({})),
            request(3, "disconnect", json!({"terminateDebuggee":false})),
        ] {
            write_message(&mut input, &message).expect("encode DAP request");
        }

        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve DAP session disconnected during configuration");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("decode DAP output") {
            messages.push(message);
        }

        let launch_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "launch"
                    && message["request_seq"] == 2
                    && message["success"] == false
            })
            .expect("pending launch receives an unsuccessful response");
        let disconnect_response = messages
            .iter()
            .position(|message| {
                message["type"] == "response"
                    && message["command"] == "disconnect"
                    && message["request_seq"] == 3
                    && message["success"] == true
            })
            .expect("disconnect receives a successful response");
        assert!(
            launch_response < disconnect_response,
            "the pending launch response must be written before the disconnect response: {messages:?}"
        );
        assert_eq!(
            messages[launch_response]["message"],
            "debug session disconnected before configurationDone"
        );
        assert!(
            disconnected.load(Ordering::Acquire),
            "disconnect must release the debug session"
        );
    }

    #[test]
    fn server_streams_exception_events_and_uses_monotonic_wire_sequences_on_shutdown() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let exception = DebuggerEvent::Exception(ExceptionEvent {
            value: DebugValue {
                value_type: "string".to_owned(),
                preview: "failure".to_owned(),
                object_id: None,
                availability: "available".to_owned(),
                truncated: false,
            },
            frame_id: "frame-internal".to_owned(),
            location: None,
            caught: false,
        });
        let provider = TestProvider {
            session: Some(TestSession::new(Some(exception), Arc::clone(&disconnected))),
        };
        let requests = [
            request(1, "initialize", json!({})),
            request(2, "launch", json!({})),
            request(3, "configurationDone", json!({})),
            request(4, "exceptionInfo", json!({"threadId":1})),
            request(5, "continue", json!({})),
            request(6, "exceptionInfo", json!({"threadId":1})),
        ];
        let mut input = Vec::new();
        for message in requests {
            write_message(&mut input, &message).expect("write request frame");
        }
        let mut output = Vec::new();
        DapServer::new(provider)
            .serve(Cursor::new(input), &mut output)
            .expect("serve DAP session");

        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).expect("read DAP output") {
            messages.push(message);
        }
        let sequences = messages
            .iter()
            .map(|message| message["seq"].as_u64().expect("server seq"))
            .collect::<Vec<_>>();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(messages.iter().any(
            |message| message["event"] == "stopped" && message["body"]["reason"] == "exception"
        ));
        assert!(messages.iter().any(|message| {
            message["event"] == "output"
                && message["body"]["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("failure"))
        }));
        let exception_info = messages
            .iter()
            .find(|message| {
                message["type"] == "response"
                    && message["command"] == "exceptionInfo"
                    && message["request_seq"] == 4
            })
            .expect("exceptionInfo response");
        assert_eq!(exception_info["success"], true);
        assert_eq!(exception_info["body"]["breakMode"], "unhandled");
        assert_eq!(exception_info["body"]["details"]["message"], "failure");
        assert!(
            exception_info["body"]["details"]["stackTrace"]
                .as_str()
                .is_some_and(|trace| trace.contains("main"))
        );
        let stale_exception_info = messages
            .iter()
            .find(|message| {
                message["type"] == "response"
                    && message["command"] == "exceptionInfo"
                    && message["request_seq"] == 6
            })
            .expect("stale exceptionInfo response");
        assert_eq!(stale_exception_info["success"], false);
        assert!(disconnected.load(Ordering::Acquire));
    }

    #[test]
    fn terminate_requests_execution_shutdown_without_closing_the_dap_session() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let session = TestSession::new(None, Arc::clone(&disconnected));
        let termination_requested = Arc::clone(&session.termination_requested);
        let mut provider = TestProvider {
            session: Some(session),
        };
        let mut adapter = RequestAdapter::new();
        let mut active = None;
        let mut initialized = false;
        let mut configured = false;

        for (seq, command) in [(1, "initialize"), (2, "launch")] {
            let (response, _) = adapter.handle_request(
                &mut provider,
                &request(seq, command, json!({})),
                &mut active,
                &mut initialized,
                &mut configured,
            );
            assert_eq!(response["success"], true);
        }

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(3, "terminate", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::None);
        assert!(termination_requested.load(Ordering::Acquire));
        assert!(!disconnected.load(Ordering::Acquire));
        assert!(
            active.is_some(),
            "terminate must retain the session for exit events"
        );

        let (response, status) = adapter.handle_request(
            &mut provider,
            &request(4, "disconnect", json!({"terminateDebuggee":false})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        assert_eq!(status, ServerCommand::Disconnected);
        assert!(disconnected.load(Ordering::Acquire));
        assert!(active.is_none());
    }

    #[test]
    fn malformed_requests_and_stale_frame_references_fail_closed() {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut provider = TestProvider {
            session: Some(TestSession::new(None, disconnected)),
        };
        let mut adapter = RequestAdapter::new();
        let mut active = None;
        let mut initialized = false;
        let mut configured = false;

        let (response, _) = adapter.handle_request(
            &mut provider,
            &json!({"seq":0,"type":"request","command":"initialize"}),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], false);

        let (response, _) = adapter.handle_request(
            &mut provider,
            &json!({"seq":1,"type":"event","event":"stopped"}),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], false);

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(2, "launch", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(
            response["success"], false,
            "launch before initialize must be rejected"
        );

        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(3, "initialize", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        let (response, _) = adapter.handle_request(
            &mut provider,
            &request(4, "attach", json!({})),
            &mut active,
            &mut initialized,
            &mut configured,
        );
        assert_eq!(response["success"], true);
        adapter.frame_refs.insert(77, "expired-frame".to_owned());
        adapter.clear_references();
        assert!(!adapter.frame_refs.contains_key(&77));
    }

    struct NativeWireWriter {
        output: Arc<Mutex<Vec<u8>>>,
        flushed: mpsc::Sender<()>,
    }

    impl Write for NativeWireWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output
                .lock()
                .map_err(|_| io::Error::other("native DAP test output lock is poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.flushed.send(());
            Ok(())
        }
    }

    fn native_wire_messages(output: &Arc<Mutex<Vec<u8>>>) -> Vec<Value> {
        let bytes = output.lock().expect("native DAP output lock").clone();
        let mut reader = Cursor::new(bytes);
        let mut messages = Vec::new();
        while let Ok(Some(message)) = read_message(&mut reader) {
            messages.push(message);
        }
        messages
    }

    fn wait_native_wire_message(
        flushed: &mpsc::Receiver<()>,
        output: &Arc<Mutex<Vec<u8>>>,
        predicate: impl Fn(&Value) -> bool,
        description: &str,
    ) -> Value {
        loop {
            if let Some(message) = native_wire_messages(output)
                .into_iter()
                .find(|message| predicate(message))
            {
                return message;
            }
            flushed
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| panic!("timed out waiting for {description}: {error}"));
        }
    }

    fn wait_native_wire_response(
        flushed: &mpsc::Receiver<()>,
        output: &Arc<Mutex<Vec<u8>>>,
        sequence: u64,
        command: &str,
    ) -> Value {
        wait_native_wire_message(
            flushed,
            output,
            |message| {
                message["type"] == "response"
                    && message["request_seq"] == sequence
                    && message["command"] == command
            },
            &format!("{command} response #{sequence}"),
        )
    }

    fn wait_native_stopped(
        flushed: &mpsc::Receiver<()>,
        output: &Arc<Mutex<Vec<u8>>>,
        ordinal: usize,
    ) -> Value {
        loop {
            let stopped = native_wire_messages(output)
                .into_iter()
                .filter(|message| message["type"] == "event" && message["event"] == "stopped")
                .collect::<Vec<_>>();
            if let Some(event) = stopped.get(ordinal.saturating_sub(1)) {
                return event.clone();
            }
            flushed
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| {
                    panic!("timed out waiting for stopped event #{ordinal}: {error}")
                });
        }
    }

    fn send_native_wire_request(
        input: &mpsc::Sender<Vec<u8>>,
        sequence: u64,
        command: &str,
        arguments: Value,
    ) {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &request(sequence, command, arguments))
            .expect("encode native DAP request");
        input.send(bytes).expect("send native DAP request");
    }

    #[test]
    fn live_native_debugger_session_is_exposed_through_dap_wire_with_mixed_stack_and_locals() {
        use ogma_compiler::compile_to_bytecode;
        use ogma_embedding::{
            Engine, EngineConfig, ExecutionCompletion, HostCallCompletion, HostError,
            HostFunctionDescriptor, NativeDebugBinding, NativeDebugFunction, NativeDebugRange,
            NativeDebugSafepoint, NativeFrameDescriptor, NativeSafepointMap, SourceLocation,
            SourcePosition,
        };
        use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
        use oxc_allocator::Allocator;

        const NATIVE_FUNCTION_ID: u64 = 0xDA7;
        const NATIVE_CALLBACK_ID: u64 = 0xDA8;
        const MAIN_SOURCE: &str = "function main() {\n  const target = { answer: 42 };\n  globalThis.nativeBridge(target);\n  return target.answer;\n}\n";

        let allocator = Allocator::default();
        let source = SourceFile::new("dap-live-main", "src/main.ts", None, MAIN_SOURCE)
            .expect("test source");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("parse real interpreter caller");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("compile real interpreter caller")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();

        let engine = Engine::new(EngineConfig::default()).expect("engine");
        let mut context = engine
            .create_owned_context()
            .expect("owned Runtime/Context");
        context
            .load_module(artifacts)
            .expect("load verified interpreter artifact");
        let main_id = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "main")
            .expect("main entry")
            .id;
        let slot = context
            .register_host_function(
                HostFunctionDescriptor::new(NATIVE_CALLBACK_ID, "nativeBridge"),
                |call, arguments| {
                    let value = *arguments.first().ok_or(HostError::Denied)?;
                    let native_frame = call
                        .enter_native_frame(
                            NativeFrameDescriptor {
                                function_id: NATIVE_FUNCTION_ID,
                                root_slot_count: 1,
                                safepoints: vec![
                                    NativeSafepointMap {
                                        id: 1,
                                        live_slots: vec![0],
                                    },
                                    NativeSafepointMap {
                                        id: 2,
                                        live_slots: Vec::new(),
                                    },
                                ],
                            },
                            1,
                            &[(0, value)],
                        )
                        .map_err(HostError::Runtime)?;
                    let execution_frame =
                        match call.push_native_execution_frame(NATIVE_FUNCTION_ID, native_frame) {
                            Ok(frame) => frame,
                            Err(_) => {
                                let _ = call.leave_native_frame(native_frame);
                                return Err(HostError::CallbackFailed);
                            }
                        };

                    // Exercise the same owner-thread native safepoint method used
                    // by embedding backends, against a live OGM-65 shadow frame.
                    let poll = call.debug_native_safepoint(NATIVE_FUNCTION_ID, 1, 16);
                    let pop = call.pop_native_execution_frame(execution_frame);
                    let leave = call.leave_native_frame(native_frame);
                    poll.map_err(|_| HostError::CallbackFailed)?;
                    pop.map_err(|_| HostError::CallbackFailed)?;
                    leave.map_err(HostError::Runtime)?;
                    Ok(HostCallCompletion::Normal(value))
                },
            )
            .expect("register native callback");
        let native_bridge = context
            .create_host_function(slot)
            .expect("create host Function");
        let global = context.global_this().expect("globalThis");
        let native_bridge_value = context
            .resolve(native_bridge)
            .expect("resolve host Function");
        context
            .define_own_data_property(global, "nativeBridge", native_bridge_value)
            .expect("install host Function");

        let (mut debugger, handle) = context
            .create_debugger_session()
            .expect("create production DebuggerSession");
        let native_source = DebugSourceFile {
            source_id: "native_source_dap_live".to_owned(),
            path: "src/native.ts".to_owned(),
            language: "typescript".to_owned(),
            sha256: Some("a".repeat(64)),
        };
        let native_location = |line, start_column, end_column| SourceLocation {
            origin: "user".to_owned(),
            source_id: Some(native_source.source_id.clone()),
            source_path: Some(native_source.path.clone()),
            source_language: Some(native_source.language.clone()),
            source_sha256: native_source.sha256.clone(),
            start: Some(SourcePosition {
                line,
                column: start_column,
            }),
            end: Some(SourcePosition {
                line,
                column: end_column,
            }),
            reason: None,
            scope_id: Some("native_scope".to_owned()),
            binding_ids: if line == 1 {
                vec!["native_target".to_owned()]
            } else {
                Vec::new()
            },
            inline_chain: Vec::new(),
        };
        debugger
            .register_native_debug_function(NativeDebugFunction {
                function_id: NATIVE_FUNCTION_ID,
                function_name: "native_worker".to_owned(),
                code_generation: CodeGeneration {
                    id: "dap_live_native_codegen".to_owned(),
                    version: "1".to_owned(),
                },
                backend: "test-native-host".to_owned(),
                target_triple: "x86_64-pc-windows-msvc".to_owned(),
                source_files: vec![native_source.clone()],
                source_ranges: vec![
                    NativeDebugRange {
                        start_offset: 8,
                        end_offset: 32,
                        location: native_location(1, 0, 14),
                    },
                    NativeDebugRange {
                        start_offset: 32,
                        end_offset: 48,
                        location: native_location(2, 0, 14),
                    },
                ],
                safepoints: vec![
                    NativeDebugSafepoint {
                        safepoint_id: 1,
                        native_offset: 16,
                        expected_live_slots: vec![0],
                    },
                    NativeDebugSafepoint {
                        safepoint_id: 2,
                        native_offset: 40,
                        expected_live_slots: Vec::new(),
                    },
                ],
                bindings: vec![NativeDebugBinding {
                    id: "native_target".to_owned(),
                    name: "nativeTarget".to_owned(),
                    mutable: false,
                    root_slot: Some(0),
                }],
                separate_postmortem_symbols: false,
            })
            .expect("register native source and safepoint metadata");
        let sources = debugger
            .source_files()
            .expect("merged interpreter/native sources");
        debugger
            .request_pause()
            .expect("request initial configuration pause");

        let output = Arc::new(Mutex::new(Vec::new()));
        let (flushed_sender, flushed_receiver) = mpsc::channel();
        let (input_sender, input_receiver) = mpsc::channel();
        let server_output = Arc::clone(&output);
        let source_root = std::env::temp_dir().join("ogma-dap-live-native");
        // Recover the owner thread if an assertion in the wire client fails
        // while execution is paused and waiting for a DAP command.
        let recovery_handle = handle.clone();
        let provider = AttachedDebuggeeProvider::new(AttachedDebuggeeSession::new(
            handle,
            sources,
            source_root,
            None,
        ));
        let server = thread::spawn(move || {
            DapServer::new(provider).serve(
                ChannelReader::new(input_receiver),
                NativeWireWriter {
                    output: server_output,
                    flushed: flushed_sender,
                },
            )
        });

        send_native_wire_request(&input_sender, 1, "initialize", json!({}));
        send_native_wire_request(&input_sender, 2, "attach", json!({}));
        send_native_wire_request(&input_sender, 3, "configurationDone", json!({}));
        wait_native_wire_response(&flushed_receiver, &output, 1, "initialize");
        wait_native_wire_message(
            &flushed_receiver,
            &output,
            |message| message["type"] == "event" && message["event"] == "initialized",
            "initialized event",
        );
        wait_native_wire_response(&flushed_receiver, &output, 3, "configurationDone");
        wait_native_wire_response(&flushed_receiver, &output, 2, "attach");

        let client_output = Arc::clone(&output);
        let client_flushed = flushed_receiver;
        let client_input = input_sender.clone();
        let (client_completed_sender, client_completed_receiver) = mpsc::channel();
        let watchdog = thread::spawn(move || {
            if client_completed_receiver
                .recv_timeout(Duration::from_secs(30))
                .is_err()
            {
                let _ = recovery_handle.detach();
            }
        });
        let client = thread::spawn(move || {
            wait_native_stopped(&client_flushed, &client_output, 1);

            send_native_wire_request(&client_input, 4, "ogma/nativeCapabilities", json!({}));
            let capabilities = wait_native_wire_response(
                &client_flushed,
                &client_output,
                4,
                "ogma/nativeCapabilities",
            );
            assert_eq!(capabilities["success"], true, "{capabilities}");
            let target = capabilities["body"]["targets"]
                .as_array()
                .and_then(|targets| {
                    targets
                        .iter()
                        .find(|target| target["backend"] == "test-native-host")
                })
                .expect("live native target appears in DAP capability matrix");
            assert_eq!(target["native_pause"], true);
            assert_eq!(target["source_breakpoints"], true);
            assert_eq!(target["source_stepping"], true);
            assert_eq!(target["root_mapped_locals"], true);
            assert_eq!(target["lexical_scopes"], false);
            assert_eq!(target["inline_frames"], false);

            send_native_wire_request(
                &client_input,
                5,
                "setBreakpoints",
                json!({
                    "source":{"path":"src/native.ts"},
                    "breakpoints":[{"line":1}]
                }),
            );
            let breakpoints =
                wait_native_wire_response(&client_flushed, &client_output, 5, "setBreakpoints");
            assert_eq!(breakpoints["success"], true, "{breakpoints}");
            assert_eq!(breakpoints["body"]["breakpoints"][0]["verified"], true);

            send_native_wire_request(&client_input, 6, "continue", json!({"threadId":1}));
            let continued =
                wait_native_wire_response(&client_flushed, &client_output, 6, "continue");
            assert_eq!(continued["success"], true, "{continued}");
            wait_native_stopped(&client_flushed, &client_output, 2);

            send_native_wire_request(&client_input, 7, "stackTrace", json!({"threadId":1}));
            let stack = wait_native_wire_response(&client_flushed, &client_output, 7, "stackTrace");
            assert_eq!(stack["success"], true, "{stack}");
            let frames = stack["body"]["stackFrames"]
                .as_array()
                .expect("real DAP mixed stack");
            assert_eq!(frames.len(), 3, "{frames:?}");
            assert_eq!(frames[0]["name"], "native_worker");
            assert_eq!(frames[0]["line"], 1);
            assert_eq!(frames[0]["source"]["name"], "native.ts");
            assert!(
                frames[0]["source"]["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("src/native.ts")),
                "native frame source resolves through DAP sourceRoot: {}",
                frames[0]["source"]
            );
            assert_eq!(frames[1]["name"], "nativeBridge");
            assert_eq!(frames[2]["name"], "main");
            assert!(frames[1]["line"].as_u64().is_some());
            assert!(frames[2]["line"].as_u64().is_some());

            let native_frame_id = frames[0]["id"].as_u64().expect("native DAP frame ID");
            send_native_wire_request(
                &client_input,
                8,
                "scopes",
                json!({"frameId":native_frame_id}),
            );
            let scopes = wait_native_wire_response(&client_flushed, &client_output, 8, "scopes");
            assert_eq!(scopes["success"], true, "{scopes}");
            let native_scope = scopes["body"]["scopes"]
                .as_array()
                .and_then(|scopes| scopes.iter().find(|scope| scope["name"] == "Native locals"))
                .expect("root-mapped native locals scope");
            let variables_reference = native_scope["variablesReference"]
                .as_u64()
                .expect("native locals variables reference");

            send_native_wire_request(
                &client_input,
                9,
                "variables",
                json!({"variablesReference":variables_reference}),
            );
            let variables =
                wait_native_wire_response(&client_flushed, &client_output, 9, "variables");
            assert_eq!(variables["success"], true, "{variables}");
            let native_target = variables["body"]["variables"]
                .as_array()
                .and_then(|items| items.iter().find(|item| item["name"] == "nativeTarget"))
                .expect("DAP exposes the live OGM-65 root binding");
            assert_eq!(native_target["type"], "object");
            let object_reference = native_target["variablesReference"]
                .as_u64()
                .filter(|reference| *reference > 0)
                .expect("rooted native object can be expanded");

            send_native_wire_request(
                &client_input,
                10,
                "variables",
                json!({"variablesReference":object_reference}),
            );
            let properties =
                wait_native_wire_response(&client_flushed, &client_output, 10, "variables");
            assert_eq!(properties["success"], true, "{properties}");
            assert!(
                properties["body"]["variables"]
                    .as_array()
                    .is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item["name"] == "answer" && item["value"] == "42")
                    }),
                "DAP expands the rooted native object's properties: {properties}"
            );

            send_native_wire_request(&client_input, 11, "continue", json!({"threadId":1}));
            let resumed =
                wait_native_wire_response(&client_flushed, &client_output, 11, "continue");
            assert_eq!(resumed["success"], true, "{resumed}");
            send_native_wire_request(
                &client_input,
                12,
                "disconnect",
                json!({"terminateDebuggee":false}),
            );
            let disconnected =
                wait_native_wire_response(&client_flushed, &client_output, 12, "disconnect");
            assert_eq!(disconnected["success"], true, "{disconnected}");
            client_completed_sender
                .send(())
                .expect("notify native DAP watchdog");
        });

        let execution = context
            .execute_debugged(&main_id, &[], Default::default(), &mut debugger)
            .expect("execute real interpreter/native mixed call under debugger");
        assert!(
            matches!(
                execution.completion,
                ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
            ),
            "mixed execution completes normally: {:?}",
            execution.completion
        );
        client
            .join()
            .expect("DAP client completes native debug session");
        watchdog
            .join()
            .expect("native DAP watchdog exits after client completion");
        drop(input_sender);
        server
            .join()
            .expect("DAP server thread")
            .expect("DAP server finishes normally");
    }
}
