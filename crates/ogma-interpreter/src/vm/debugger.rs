//! Owner-thread production interpreter adapter for the backend-neutral Debugger API.
//!
//! The controller carries immutable DTOs over a bounded command queue. It never
//! receives Runtime values, VM frames, registers, heap cells or GC handles.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::{self, ThreadId};
use std::time::Duration;

use ogma_bytecode::ArtifactJsonValue as JsonValue;
use ogma_runtime::{
    CallActivation, CompletePropertyDescriptor, Heap, HeapError, HostHandle,
    MAX_NATIVE_ROOT_MAP_ENTRIES, MAX_NATIVE_ROOT_SLOTS, MAX_NATIVE_SAFEPOINTS, NativeFrameToken,
    Value, ValueType,
};

use super::{
    ExecutableModule, ExecutionState, FunctionImage, InstructionLocation, RegisterValue, VmFrame,
};

const COMMAND_QUEUE_CAPACITY: usize = 64;
const MAX_INSPECTION_PROPERTIES: usize = 128;
const MAX_PREVIEW_CHARS: usize = 1024;
const MAX_OBJECT_HANDLES: usize = 4096;
static NEXT_DEBUGGER_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
/// Error returned when a debugger command or inspection operation is unavailable.
pub struct DebuggerError {
    message: String,
}

impl DebuggerError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DebuggerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DebuggerError {}

impl From<HeapError> for DebuggerError {
    fn from(error: HeapError) -> Self {
        Self::new(format!("Runtime inspection failed: {error:?}"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Stable identity and version of the loaded executable code generation.
pub struct CodeGeneration {
    /// Describes this debugger snapshot field.
    pub id: String,
    /// Describes this debugger snapshot field.
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Source file identity exposed to debugger transports without Runtime internals.
pub struct DebugSourceFile {
    /// Canonical source identity used by the Debugger API.
    pub source_id: String,
    /// Workspace-relative source path carried by verified debug metadata.
    pub path: String,
    /// Source language recorded by the compiler.
    pub language: String,
    /// Optional SHA-256 source digest.
    pub sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Source position with one-based line and zero-based UTF-16 column.
pub struct SourcePosition {
    /// Describes this debugger snapshot field.
    pub line: u32,
    /// Describes this debugger snapshot field.
    pub column: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Source span and lexical identity resolved from verified bytecode metadata.
pub struct SourceLocation {
    /// Describes this debugger snapshot field.
    pub origin: String,
    /// Describes this debugger snapshot field.
    pub source_id: Option<String>,
    /// Workspace-relative source path for user-authored locations.
    pub source_path: Option<String>,
    /// Source language for user-authored locations.
    pub source_language: Option<String>,
    /// Describes this debugger snapshot field.
    pub source_sha256: Option<String>,
    /// Describes this debugger snapshot field.
    pub start: Option<SourcePosition>,
    /// Describes this debugger snapshot field.
    pub end: Option<SourcePosition>,
    /// Describes this debugger snapshot field.
    pub reason: Option<String>,
    /// Describes this debugger snapshot field.
    pub scope_id: Option<String>,
    /// Describes this debugger snapshot field.
    pub binding_ids: Vec<String>,
    /// Inline call-chain metadata; empty for the register interpreter.
    pub inline_chain: Vec<InlineFrame>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// One source-address interval emitted by a native compiler.
pub struct NativeDebugRange {
    /// Inclusive function-relative machine-code offset.
    pub start_offset: u32,
    /// Exclusive function-relative machine-code offset.
    pub end_offset: u32,
    /// Verified source identity and span for this machine-code interval.
    pub location: SourceLocation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Exact native machine-code offset associated with one OGM-65 root safepoint.
pub struct NativeDebugSafepoint {
    /// Stable function-local root-map identity used by the native frame descriptor.
    pub safepoint_id: u32,
    /// Function-relative machine-code offset at which the matching debugger poll runs.
    pub native_offset: u32,
    /// Exact sorted OGM-65 live-slot set copied from the native frame descriptor.
    ///
    /// The Runtime Heap remains authoritative. Every debugger poll compares this
    /// metadata copy with the active descriptor before publishing a source stop.
    pub expected_live_slots: Vec<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// A native binding whose managed reference is published in a precise GC root slot.
pub struct NativeDebugBinding {
    /// Stable Core IR binding identity.
    pub id: String,
    /// Source-level display name.
    pub name: String,
    /// Whether source metadata declares the binding mutable.
    pub mutable: bool,
    /// Native shadow-root slot containing the value at applicable safepoints.
    /// None means that the compiler has no live, inspectable value location.
    pub root_slot: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Verified native debug information registered before a debugged execution starts.
pub struct NativeDebugFunction {
    /// Stable numeric identity shared with the OGM-65 native frame descriptor.
    pub function_id: u64,
    /// Source-level function name.
    pub function_name: String,
    /// Native code-generation identity.
    pub code_generation: CodeGeneration,
    /// Backend identifier, for example cranelift or llvm.
    pub backend: String,
    /// Exact target triple the metadata was generated for.
    pub target_triple: String,
    /// Source files referenced by this function's ranges.
    pub source_files: Vec<DebugSourceFile>,
    /// Sorted, non-overlapping function-relative source-address ranges.
    pub source_ranges: Vec<NativeDebugRange>,
    /// Exact OGM-65 root safepoints that also perform debugger polling.
    pub safepoints: Vec<NativeDebugSafepoint>,
    /// Optional explicit binding-to-root-slot mappings.
    pub bindings: Vec<NativeDebugBinding>,
    /// The compiler emitted a separate post-mortem symbol artifact.
    pub separate_postmortem_symbols: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Declared native debugging capabilities for one backend and target pair.
pub struct NativeDebugTargetCapabilities {
    /// Native compiler/backend identifier.
    pub backend: String,
    /// Exact target triple.
    pub target_triple: String,
    /// Native debugger polls can pause at published safe points.
    pub native_pause: bool,
    /// Native instruction ranges resolve to verified source lines.
    pub source_breakpoints: bool,
    /// Source stepping advances between mapped native safe points.
    pub source_stepping: bool,
    /// At least one binding has an explicit managed root-slot location.
    pub root_mapped_locals: bool,
    /// Optimized native lexical scope trees are available.
    pub lexical_scopes: bool,
    /// Native inline frames can be reconstructed accurately.
    pub inline_frames: bool,
    /// Tail-call frames can be reconstructed.
    pub tail_call_frames: bool,
    /// Native unwind and exception debug metadata is available.
    pub unwind_and_exception_metadata: bool,
    /// Separate post-mortem symbols exist for stripped native artifacts.
    pub separate_postmortem_symbols: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// One inlined frame in a native or optimized source call chain.
pub struct InlineFrame {
    /// Stable inlined function identity.
    pub function: String,
    /// Stable source file identity.
    pub file: String,
    /// Inclusive source start.
    pub start: SourcePosition,
    /// Exclusive source end.
    pub end: SourcePosition,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Source breakpoint and its current verification result.
pub struct Breakpoint {
    /// Describes this debugger snapshot field.
    pub id: String,
    /// Describes this debugger snapshot field.
    pub source_id: String,
    /// Describes this debugger snapshot field.
    pub source_sha256: Option<String>,
    /// Describes this debugger snapshot field.
    pub code_generation: Option<CodeGeneration>,
    /// Describes this debugger snapshot field.
    pub line: u32,
    /// Describes this debugger snapshot field.
    pub column: Option<u32>,
    /// Describes this debugger snapshot field.
    pub verified: bool,
    /// Describes this debugger snapshot field.
    pub message: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Immutable preview of a Runtime value with an optional opaque object reference.
pub struct DebugValue {
    /// Describes this debugger snapshot field.
    pub value_type: String,
    /// Describes this debugger snapshot field.
    pub preview: String,
    /// Describes this debugger snapshot field.
    pub object_id: Option<String>,
    /// Describes this debugger snapshot field.
    pub availability: String,
    /// Describes this debugger snapshot field.
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Read-only snapshot of a local or closure-captured binding.
pub struct VariableSnapshot {
    /// Describes this debugger snapshot field.
    pub binding_id: String,
    /// Describes this debugger snapshot field.
    pub name: String,
    /// Describes this debugger snapshot field.
    pub mutable: bool,
    /// Describes this debugger snapshot field.
    pub availability: String,
    /// Describes this debugger snapshot field.
    pub value: DebugValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Lexical scope snapshot at a paused source position.
pub struct ScopeSnapshot {
    /// Stable lexical scope identity.
    pub id: String,
    /// Human-readable scope name.
    pub name: String,
    /// Parent scope identity in the current function.
    pub parent_id: Option<String>,
    /// Source location active for this scope snapshot, when available.
    pub source_location: Option<SourceLocation>,
    /// Immutable variable snapshots owned by this lexical scope.
    pub variables: Vec<VariableSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Immutable view of an active interpreter call frame.
pub struct StackFrameSnapshot {
    /// Describes this debugger snapshot field.
    pub id: String,
    /// Describes this debugger snapshot field.
    pub function_id: String,
    /// Describes this debugger snapshot field.
    pub function_name: String,
    /// Describes this debugger snapshot field.
    pub code_generation: CodeGeneration,
    /// Describes this debugger snapshot field.
    pub location: Option<SourceLocation>,
    /// Describes this debugger snapshot field.
    pub scope_ids: Vec<String>,
    /// Describes this debugger snapshot field.
    pub backend: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Notification that execution stopped for a breakpoint, pause or source step.
pub struct StoppedEvent {
    /// Describes this debugger snapshot field.
    pub reason: String,
    /// Describes this debugger snapshot field.
    pub frame_id: String,
    /// Describes this debugger snapshot field.
    pub location: Option<SourceLocation>,
    /// Describes this debugger snapshot field.
    pub description: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Notification for a thrown value in the supported interpreter subset.
pub struct ExceptionEvent {
    /// Describes this debugger snapshot field.
    pub value: DebugValue,
    /// Describes this debugger snapshot field.
    pub frame_id: String,
    /// Describes this debugger snapshot field.
    pub location: Option<SourceLocation>,
    /// Describes this debugger snapshot field.
    pub caught: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Backend-neutral event emitted by an execution debugger.
pub enum DebuggerEvent {
    /// Execution paused at a breakpoint, explicit pause or source step.
    Stopped(StoppedEvent),
    /// The current execution propagated a thrown value.
    Exception(ExceptionEvent),
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Own data-property descriptor snapshot; accessors are never evaluated.
pub struct InspectedProperty {
    /// Describes this debugger snapshot field.
    pub name: String,
    /// Describes this debugger snapshot field.
    pub value: DebugValue,
    /// Describes this debugger snapshot field.
    pub enumerable: bool,
    /// Describes this debugger snapshot field.
    pub writable: bool,
    /// Describes this debugger snapshot field.
    pub configurable: bool,
    /// Describes this debugger snapshot field.
    pub is_accessor: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Bounded, descriptor-only view of a managed Runtime object.
pub struct InspectedObject {
    /// Describes this debugger snapshot field.
    pub object_id: String,
    /// Describes this debugger snapshot field.
    pub is_proxy: bool,
    /// Describes this debugger snapshot field.
    pub properties: Vec<InspectedProperty>,
    /// Describes this debugger snapshot field.
    pub truncated: bool,
}

#[derive(Clone, Debug)]
struct SourceFile {
    path: String,
    language: String,
    sha256: Option<String>,
    canonical_id: String,
}

#[derive(Clone, Debug)]
struct SourceRecord {
    function_id: String,
    location: SourceLocation,
    code_generation: CodeGeneration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ModuleFunctionIdentity {
    code_generation: CodeGeneration,
    code_cache_id: String,
    code_cache_version: String,
    code_sha256: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SourceKey {
    function_id: String,
    source_id: String,
    line: u32,
    column: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StepMode {
    Into,
    Over,
    Out,
}

#[derive(Clone, Debug)]
struct StepRequest {
    mode: StepMode,
    base_depth: usize,
    base_key: Option<SourceKey>,
}

enum Command {
    Pause,
    SetBreakpoint {
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        code_generation: Option<CodeGeneration>,
        reply: SyncSender<Result<Breakpoint, DebuggerError>>,
    },
    RemoveBreakpoint {
        id: String,
        reply: SyncSender<Result<bool, DebuggerError>>,
    },
    ListBreakpoints {
        reply: SyncSender<Result<Vec<Breakpoint>, DebuggerError>>,
    },
    Resume {
        reply: SyncSender<Result<(), DebuggerError>>,
    },
    Step {
        mode: StepMode,
        reply: SyncSender<Result<(), DebuggerError>>,
    },
    GetStack {
        reply: SyncSender<Result<Vec<StackFrameSnapshot>, DebuggerError>>,
    },
    GetScopes {
        frame_id: String,
        reply: SyncSender<Result<Vec<ScopeSnapshot>, DebuggerError>>,
    },
    GetVariables {
        frame_id: String,
        scope_id: String,
        reply: SyncSender<Result<Vec<VariableSnapshot>, DebuggerError>>,
    },
    EvaluateIdentifier {
        frame_id: String,
        identifier: String,
        reply: SyncSender<Result<DebugValue, DebuggerError>>,
    },
    InspectObject {
        object_id: String,
        limit: usize,
        reply: SyncSender<Result<InspectedObject, DebuggerError>>,
    },
    EventMessage {
        reply: SyncSender<Result<Option<DebuggerEvent>, DebuggerError>>,
    },
    Detach {
        reply: SyncSender<Result<(), DebuggerError>>,
    },
    #[cfg(test)]
    CollectGarbageForTest {
        reply: SyncSender<Result<(), DebuggerError>>,
    },
}

/// Thread-safe command endpoint. Runtime and VM state never cross this boundary.
#[derive(Clone)]
pub struct DebuggerHandle {
    commands: SyncSender<Command>,
    events: Arc<Mutex<Receiver<DebuggerEvent>>>,
    active: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    owner_thread: ThreadId,
    session_id: String,
    native_capabilities: Arc<Mutex<Vec<NativeDebugTargetCapabilities>>>,
}

impl DebuggerHandle {
    /// Stable execution backend name.
    pub fn backend_name(&self) -> &'static str {
        "interpreter"
    }

    /// Capabilities supported by the production interpreter backend.
    pub fn backend_capabilities(&self) -> BTreeMap<String, bool> {
        [
            ("pause", true),
            ("breakpoints", true),
            ("stepInto", true),
            ("stepOver", true),
            ("stepOut", true),
            ("callStack", true),
            ("scopes", true),
            ("safeInspection", self.active.load(Ordering::Acquire)),
            ("executionFinished", self.finished.load(Ordering::Acquire)),
            ("exceptionEvents", true),
            ("nativeFrames", true),
            (
                "nativePause",
                self.native_capabilities()
                    .iter()
                    .any(|item| item.native_pause),
            ),
            (
                "nativeSourceBreakpoints",
                self.native_capabilities()
                    .iter()
                    .any(|item| item.source_breakpoints),
            ),
            (
                "nativeSourceStepping",
                self.native_capabilities()
                    .iter()
                    .any(|item| item.source_stepping),
            ),
            (
                "nativeRootMappedLocals",
                self.native_capabilities()
                    .iter()
                    .any(|item| item.root_mapped_locals),
            ),
        ]
        .into_iter()
        .map(|(name, enabled)| (name.to_owned(), enabled))
        .collect()
    }

    /// Returns native capabilities declared by registered backend/target pairs.
    pub fn native_capabilities(&self) -> Vec<NativeDebugTargetCapabilities> {
        self.native_capabilities
            .lock()
            .map(|items| items.clone())
            .unwrap_or_default()
    }

    /// Unique identity of this execution session.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn ensure_remote_thread(&self) -> Result<(), DebuggerError> {
        if thread::current().id() == self.owner_thread {
            return Err(DebuggerError::new(
                "DebuggerHandle must be used from a control thread, not the Runtime owner thread",
            ));
        }
        if !self.active.load(Ordering::Acquire) {
            return Err(DebuggerError::new(
                "debugger execution session is not active",
            ));
        }
        Ok(())
    }

    fn request<T>(
        &self,
        create: impl FnOnce(SyncSender<Result<T, DebuggerError>>) -> Command,
    ) -> Result<T, DebuggerError> {
        self.ensure_remote_thread()?;
        let (reply, receiver) = mpsc::sync_channel(1);
        self.commands.send(create(reply)).map_err(|_| {
            DebuggerError::new("debugger owner thread is no longer servicing commands")
        })?;
        receiver
            .recv()
            .map_err(|_| DebuggerError::new("debugger owner thread dropped a command response"))?
    }

    /// Requests a pause at the next supported interpreter or native debugger safe point.
    pub fn request_pause(&self) -> Result<(), DebuggerError> {
        self.ensure_remote_thread()?;
        self.commands.send(Command::Pause).map_err(|_| {
            DebuggerError::new("debugger owner thread is no longer servicing commands")
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn set_breakpoint(
        &self,
        source_id: impl Into<String>,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        code_generation: Option<CodeGeneration>,
    ) -> Result<Breakpoint, DebuggerError> {
        let source_id = source_id.into();
        self.request(|reply| Command::SetBreakpoint {
            source_id,
            line,
            column,
            sha256,
            code_generation,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn remove_breakpoint(&self, id: impl Into<String>) -> Result<bool, DebuggerError> {
        let id = id.into();
        self.request(|reply| Command::RemoveBreakpoint { id, reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn list_breakpoints(&self) -> Result<Vec<Breakpoint>, DebuggerError> {
        self.request(|reply| Command::ListBreakpoints { reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn resume(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::Resume { reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn step_into(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::Step {
            mode: StepMode::Into,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn step_over(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::Step {
            mode: StepMode::Over,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn step_out(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::Step {
            mode: StepMode::Out,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn get_stack(&self) -> Result<Vec<StackFrameSnapshot>, DebuggerError> {
        self.request(|reply| Command::GetStack { reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn get_scopes(
        &self,
        frame_id: impl Into<String>,
    ) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        let frame_id = frame_id.into();
        self.request(|reply| Command::GetScopes { frame_id, reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn get_variables(
        &self,
        frame_id: impl Into<String>,
        scope_id: impl Into<String>,
    ) -> Result<Vec<VariableSnapshot>, DebuggerError> {
        let frame_id = frame_id.into();
        let scope_id = scope_id.into();
        self.request(|reply| Command::GetVariables {
            frame_id,
            scope_id,
            reply,
        })
    }

    /// Evaluates a single identifier or binding ID. Expressions and user code are never executed.
    pub fn evaluate_identifier(
        &self,
        frame_id: impl Into<String>,
        identifier: impl Into<String>,
    ) -> Result<DebugValue, DebuggerError> {
        let frame_id = frame_id.into();
        let identifier = identifier.into();
        self.request(|reply| Command::EvaluateIdentifier {
            frame_id,
            identifier,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn inspect_object(
        &self,
        object_id: impl Into<String>,
        limit: usize,
    ) -> Result<InspectedObject, DebuggerError> {
        let object_id = object_id.into();
        self.request(|reply| Command::InspectObject {
            object_id,
            limit,
            reply,
        })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn event_message(&self) -> Result<Option<DebuggerEvent>, DebuggerError> {
        self.request(|reply| Command::EventMessage { reply })
    }

    /// Performs this debugger operation on the owning execution.
    pub fn detach(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::Detach { reply })
    }

    #[cfg(test)]
    fn collect_garbage_for_test(&self) -> Result<(), DebuggerError> {
        self.request(|reply| Command::CollectGarbageForTest { reply })
    }

    /// Waits for the next stop/exception notification without touching Runtime state.
    pub fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<DebuggerEvent>, DebuggerError> {
        let receiver = self
            .events
            .lock()
            .map_err(|_| DebuggerError::new("debugger event lock is poisoned"))?;
        match receiver.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(DebuggerError::new("debugger event stream is closed"))
            }
        }
    }
}

/// Backend-neutral debugger command port implemented by execution backends.
///
/// No Runtime values, frames, registers, heap layout or mutable objects cross
/// this boundary; control clients receive immutable snapshots and opaque IDs.
pub trait DebuggerPort: Send + Sync {
    /// Returns the backend identifier.
    fn backend_name(&self) -> &'static str;
    /// Returns the capability map used by tooling for feature discovery.
    fn backend_capabilities(&self) -> BTreeMap<String, bool>;
    /// Returns explicit native backend/target capability declarations.
    fn native_capabilities(&self) -> Vec<NativeDebugTargetCapabilities> {
        Vec::new()
    }
    /// Returns the unique execution session identity.
    fn session_id(&self) -> &str;
    /// Adds a source breakpoint.
    fn set_breakpoint(
        &self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        code_generation: Option<CodeGeneration>,
    ) -> Result<Breakpoint, DebuggerError>;
    /// Removes a source breakpoint.
    fn remove_breakpoint(&self, id: String) -> Result<bool, DebuggerError>;
    /// Lists source breakpoints.
    fn list_breakpoints(&self) -> Result<Vec<Breakpoint>, DebuggerError>;
    /// Requests a cooperative pause.
    fn request_pause(&self) -> Result<(), DebuggerError>;
    /// Resumes execution.
    fn resume(&self) -> Result<(), DebuggerError>;
    /// Steps into the next source-level location.
    fn step_into(&self) -> Result<(), DebuggerError>;
    /// Steps over the next source-level location.
    fn step_over(&self) -> Result<(), DebuggerError>;
    /// Steps out of the current function.
    fn step_out(&self) -> Result<(), DebuggerError>;
    /// Returns immutable active call-stack snapshots.
    fn get_stack(&self) -> Result<Vec<StackFrameSnapshot>, DebuggerError>;
    /// Returns lexical scopes in one paused frame.
    fn get_scopes(&self, frame_id: String) -> Result<Vec<ScopeSnapshot>, DebuggerError>;
    /// Returns variables from one paused lexical scope.
    fn get_variables(
        &self,
        frame_id: String,
        scope_id: String,
    ) -> Result<Vec<VariableSnapshot>, DebuggerError>;
    /// Resolves a single identifier or binding ID without evaluating user code.
    fn evaluate_identifier(
        &self,
        frame_id: String,
        identifier: String,
    ) -> Result<DebugValue, DebuggerError>;
    /// Inspects bounded own data-property descriptors.
    fn inspect_object(
        &self,
        object_id: String,
        limit: usize,
    ) -> Result<InspectedObject, DebuggerError>;
    /// Returns the latest stop or exception event.
    fn event_message(&self) -> Result<Option<DebuggerEvent>, DebuggerError>;
    /// Waits for a debugger event without blocking the Runtime owner thread.
    ///
    /// Backends without an asynchronous event channel may keep the default and
    /// return no event; event-capable backends should override this method.
    fn recv_event_timeout(
        &self,
        _timeout: Duration,
    ) -> Result<Option<DebuggerEvent>, DebuggerError> {
        Ok(None)
    }
    /// Detaches this controller and releases retained inspection handles.
    fn detach(&self) -> Result<(), DebuggerError>;
}

impl DebuggerPort for DebuggerHandle {
    fn backend_name(&self) -> &'static str {
        DebuggerHandle::backend_name(self)
    }
    fn backend_capabilities(&self) -> BTreeMap<String, bool> {
        DebuggerHandle::backend_capabilities(self)
    }
    fn native_capabilities(&self) -> Vec<NativeDebugTargetCapabilities> {
        DebuggerHandle::native_capabilities(self)
    }
    fn session_id(&self) -> &str {
        DebuggerHandle::session_id(self)
    }
    fn set_breakpoint(
        &self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        code_generation: Option<CodeGeneration>,
    ) -> Result<Breakpoint, DebuggerError> {
        DebuggerHandle::set_breakpoint(self, source_id, line, column, sha256, code_generation)
    }
    fn remove_breakpoint(&self, id: String) -> Result<bool, DebuggerError> {
        DebuggerHandle::remove_breakpoint(self, id)
    }
    fn list_breakpoints(&self) -> Result<Vec<Breakpoint>, DebuggerError> {
        DebuggerHandle::list_breakpoints(self)
    }
    fn request_pause(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::request_pause(self)
    }
    fn resume(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::resume(self)
    }
    fn step_into(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::step_into(self)
    }
    fn step_over(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::step_over(self)
    }
    fn step_out(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::step_out(self)
    }
    fn get_stack(&self) -> Result<Vec<StackFrameSnapshot>, DebuggerError> {
        DebuggerHandle::get_stack(self)
    }
    fn get_scopes(&self, frame_id: String) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        DebuggerHandle::get_scopes(self, frame_id)
    }
    fn get_variables(
        &self,
        frame_id: String,
        scope_id: String,
    ) -> Result<Vec<VariableSnapshot>, DebuggerError> {
        DebuggerHandle::get_variables(self, frame_id, scope_id)
    }
    fn evaluate_identifier(
        &self,
        frame_id: String,
        identifier: String,
    ) -> Result<DebugValue, DebuggerError> {
        DebuggerHandle::evaluate_identifier(self, frame_id, identifier)
    }
    fn inspect_object(
        &self,
        object_id: String,
        limit: usize,
    ) -> Result<InspectedObject, DebuggerError> {
        DebuggerHandle::inspect_object(self, object_id, limit)
    }
    fn event_message(&self) -> Result<Option<DebuggerEvent>, DebuggerError> {
        DebuggerHandle::event_message(self)
    }
    fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<DebuggerEvent>, DebuggerError> {
        DebuggerHandle::recv_event_timeout(self, timeout)
    }
    fn detach(&self) -> Result<(), DebuggerError> {
        DebuggerHandle::detach(self)
    }
}

/// Read-only view of a live interpreter activation for variable inspection.
struct FrameInspection<'a> {
    image: &'a FunctionImage,
    activation: CallActivation,
    registers: &'a [RegisterValue],
}

/// Owner-thread adapter state. Create it on the same thread that owns the Runtime.
pub struct DebuggerSession {
    owner_thread: ThreadId,
    commands: Option<Receiver<Command>>,
    event_sender: mpsc::Sender<DebuggerEvent>,
    active: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    state: SessionState,
    breakpoints: BTreeMap<String, Breakpoint>,
    next_breakpoint_id: u64,
    source_files: HashMap<(String, String), SourceFile>,
    source_records: Vec<SourceRecord>,
    module_generations: HashMap<String, ModuleFunctionIdentity>,
    native_functions: BTreeMap<u64, NativeDebugFunction>,
    native_source_files: BTreeMap<String, DebugSourceFile>,
    native_capabilities: Arc<Mutex<Vec<NativeDebugTargetCapabilities>>>,
    pause_requested: bool,
    step: Option<StepRequest>,

    last_instruction: HashMap<u64, (usize, Option<SourceKey>)>,
    event: Option<DebuggerEvent>,
    object_handles: HashMap<String, HostHandle>,
    next_object_id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionState {
    Created,
    Running,
    Paused,
    Detached,
    Finished,
}

impl DebuggerSession {
    /// Creates a debugger session preloaded with the module's verified source map.
    pub fn new(module: &ExecutableModule) -> Result<(Self, DebuggerHandle), DebuggerError> {
        let (commands, receiver) = mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);
        let (event_sender, event_receiver) = mpsc::channel();
        let owner_thread = thread::current().id();
        let native_capabilities = Arc::new(Mutex::new(Vec::new()));
        let mut session = Self {
            owner_thread,
            commands: Some(receiver),
            event_sender,
            active: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
            state: SessionState::Created,
            breakpoints: BTreeMap::new(),
            next_breakpoint_id: 1,
            source_files: HashMap::new(),
            source_records: Vec::new(),
            module_generations: HashMap::new(),
            native_functions: BTreeMap::new(),
            native_source_files: BTreeMap::new(),
            native_capabilities: Arc::clone(&native_capabilities),
            pause_requested: false,
            step: None,

            last_instruction: HashMap::new(),
            event: None,
            object_handles: HashMap::new(),
            next_object_id: 1,
        };
        session.index_module(module)?;
        let handle = DebuggerHandle {
            commands,
            events: Arc::new(Mutex::new(event_receiver)),
            active: session.active.clone(),
            finished: session.finished.clone(),
            owner_thread,
            native_capabilities,
            session_id: format!(
                "debug-{}",
                NEXT_DEBUGGER_SESSION_ID.fetch_add(1, Ordering::Relaxed)
            ),
        };
        Ok((session, handle))
    }

    /// Resolves the final machine-code offset for an OGM-65 safepoint ID.
    ///
    /// Generated code carries stable function-local safepoint IDs in its native
    /// root descriptor. The final backend offset belongs to debugger metadata,
    /// because linker relaxation and instruction selection determine it only
    /// after code emission. An unregistered function returns None; a registered
    /// function with an unknown safepoint is rejected rather than guessed.
    pub(crate) fn native_offset_for_safepoint(
        &self,
        function_id: u64,
        safepoint_id: u32,
    ) -> Result<Option<u32>, DebuggerError> {
        self.ensure_owner()?;
        let Some(function) = self.native_functions.get(&function_id) else {
            return Ok(None);
        };
        let point = function
            .safepoints
            .iter()
            .find(|point| point.safepoint_id == safepoint_id)
            .ok_or_else(|| {
                DebuggerError::new(format!(
                    "native function {function_id} has no debugger mapping for safepoint {safepoint_id}"
                ))
            })?;
        Ok(Some(point.native_offset))
    }

    /// Registers one native function's verified line map before execution starts.
    ///
    /// The numeric function identity must match the OGM-65 native frame descriptor.
    /// Ranges must come from final backend addresses, never inferred instruction order.
    pub fn register_native_debug_function(
        &mut self,
        function: NativeDebugFunction,
    ) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if self.state != SessionState::Created {
            return Err(DebuggerError::new(
                "native debug metadata can only be registered before execution",
            ));
        }
        validate_native_debug_function(&function, &self.native_source_files)?;
        for file in &function.source_files {
            if self.source_files.values().any(|existing| {
                existing.canonical_id == file.source_id
                    && (existing.path != file.path
                        || existing.language != file.language
                        || existing.sha256 != file.sha256)
            }) {
                return Err(DebuggerError::new(format!(
                    "native SourceId {:?} conflicts with an interpreter source identity",
                    file.source_id
                )));
            }
        }
        if self.native_functions.contains_key(&function.function_id) {
            return Err(DebuggerError::new(format!(
                "native debug metadata for function {} is already registered",
                function.function_id
            )));
        }
        // The native ranges are validated as sorted and non-overlapping, so a
        // poll offset can resolve to at most one range. Keep registration and
        // every later poll O(log ranges), not O(ranges × safepoints).
        let mut mapped_range_indexes = BTreeSet::new();
        let mut mapped_source_lines = HashSet::new();
        let root_slots_by_binding = function
            .bindings
            .iter()
            .filter_map(|binding| binding.root_slot.map(|slot| (binding.id.as_str(), slot)))
            .collect::<HashMap<_, _>>();
        let mut root_mapped_locals = false;
        for point in &function.safepoints {
            if let Some(index) =
                native_source_range_index(&function.source_ranges, point.native_offset)
            {
                mapped_range_indexes.insert(index);
                let range = &function.source_ranges[index];
                if let (Some(source_id), Some(start)) =
                    (range.location.source_id.as_deref(), range.location.start)
                {
                    mapped_source_lines.insert((source_id.to_owned(), start.line));
                }
                // A binding is inspectable only when its declared root slot is
                // live in this exact published OGM-65 map, not merely reserved
                // somewhere in the native frame's slot array.
                root_mapped_locals |= range.location.binding_ids.iter().any(|binding_id| {
                    root_slots_by_binding
                        .get(binding_id.as_str())
                        .is_some_and(|slot| point.expected_live_slots.binary_search(slot).is_ok())
                });
            }
        }
        let native_function_id = format!("native:{}", function.function_id);
        let mut mapped_source_records = Vec::with_capacity(mapped_range_indexes.len());
        for index in mapped_range_indexes {
            let range = &function.source_ranges[index];
            // A source range is executable for debugger purposes only when at
            // least one registered native debugger poll can observe an offset
            // inside it. Otherwise a breakpoint could be reported as verified
            // but never hit.
            mapped_source_records.push(SourceRecord {
                function_id: native_function_id.clone(),
                location: range.location.clone(),
                code_generation: function.code_generation.clone(),
            });
        }
        let capabilities = NativeDebugTargetCapabilities {
            backend: function.backend.clone(),
            target_triple: function.target_triple.clone(),
            native_pause: !function.safepoints.is_empty(),
            source_breakpoints: !mapped_source_records.is_empty(),
            // One mapped poll can service breakpoints and pause, but cannot
            // prove source-to-source stepping. Require two distinct source
            // lines observed at registered native polls in this function.
            source_stepping: mapped_source_lines.len() >= 2,
            root_mapped_locals,
            lexical_scopes: false,
            inline_frames: false,
            tail_call_frames: false,
            unwind_and_exception_metadata: false,
            separate_postmortem_symbols: function.separate_postmortem_symbols,
        };
        {
            let mut matrix = self
                .native_capabilities
                .lock()
                .map_err(|_| DebuggerError::new("native capability matrix is poisoned"))?;
            if let Some(existing) = matrix.iter_mut().find(|item| {
                item.backend == capabilities.backend
                    && item.target_triple == capabilities.target_triple
            }) {
                existing.native_pause |= capabilities.native_pause;
                existing.source_breakpoints |= capabilities.source_breakpoints;
                existing.source_stepping |= capabilities.source_stepping;
                existing.root_mapped_locals |= capabilities.root_mapped_locals;
                existing.separate_postmortem_symbols |= capabilities.separate_postmortem_symbols;
            } else {
                matrix.push(capabilities);
                matrix.sort_by(|left, right| {
                    (&left.target_triple, &left.backend)
                        .cmp(&(&right.target_triple, &right.backend))
                });
            }
        }
        self.source_records.extend(mapped_source_records);
        for file in &function.source_files {
            self.native_source_files
                .entry(file.source_id.clone())
                .or_insert_with(|| file.clone());
        }
        self.native_functions.insert(function.function_id, function);
        Ok(())
    }

    /// Verifies that a session is attached to the exact code generations it indexed.
    pub(super) fn validate_module(&self, module: &ExecutableModule) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if module.functions.len() != self.module_generations.len() {
            return Err(DebuggerError::new(
                "debugger session belongs to a different executable module",
            ));
        }
        for image in module.functions.values() {
            let identity = module_function_identity(image).ok_or_else(|| {
                DebuggerError::new(format!(
                    "function {:?} has incomplete or invalid code-generation/cache identity",
                    image.id
                ))
            })?;
            if self.module_generations.get(&image.id) != Some(&identity) {
                return Err(DebuggerError::new(format!(
                    "debugger session artifact identity does not match function {:?}",
                    image.id
                )));
            }
        }
        Ok(())
    }

    fn ensure_owner(&self) -> Result<(), DebuggerError> {
        if thread::current().id() != self.owner_thread {
            return Err(DebuggerError::new(
                "debugger session access must run on the Runtime owner thread",
            ));
        }
        Ok(())
    }

    fn index_module(&mut self, module: &ExecutableModule) -> Result<(), DebuggerError> {
        // Core IR source-file IDs are local to a function. Index them with their
        // function identity first, then derive a session-wide SourceId only when
        // the same local ID is reused for different source contents.
        let mut source_groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for image in module.functions.values() {
            if !valid_api_id(&image.id) {
                return Err(DebuggerError::new(format!(
                    "function identity {:?} does not satisfy the Debugger API v1 id contract",
                    image.id
                )));
            }
            if let Some(files) = image
                .artifact
                .source_map
                .as_ref()
                .and_then(|map| map.get("files"))
                .and_then(JsonValue::as_array)
            {
                for file in files {
                    let Some(id) = file.get("id").and_then(JsonValue::as_str) else {
                        return Err(DebuggerError::new(
                            "source file metadata is missing its local id",
                        ));
                    };
                    let path = file
                        .get("path")
                        .and_then(JsonValue::as_str)
                        .filter(|value| !value.is_empty() && value.chars().count() <= 4096)
                        .ok_or_else(|| {
                            DebuggerError::new(format!("source file {id:?} has an invalid path"))
                        })?;
                    let language = file
                        .get("language")
                        .and_then(JsonValue::as_str)
                        .filter(|value| {
                            matches!(*value, "javascript" | "typescript" | "json" | "synthetic")
                        })
                        .ok_or_else(|| {
                            DebuggerError::new(format!(
                                "source file {id:?} has an invalid language"
                            ))
                        })?;
                    if !valid_api_id(id) {
                        return Err(DebuggerError::new(format!(
                            "source file id {id:?} does not satisfy the Debugger API v1 id contract"
                        )));
                    }
                    let sha256 = file
                        .get("sha256")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    if sha256.as_deref().is_some_and(|digest| {
                        digest.len() != 64
                            || !digest
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    }) {
                        return Err(DebuggerError::new(format!(
                            "source file {id:?} has an invalid SHA-256 digest"
                        )));
                    }
                    let key = (image.id.clone(), id.to_owned());
                    if self
                        .source_files
                        .insert(
                            key.clone(),
                            SourceFile {
                                path: path.to_owned(),
                                language: language.to_owned(),
                                sha256,
                                canonical_id: id.to_owned(),
                            },
                        )
                        .is_some()
                    {
                        return Err(DebuggerError::new(format!(
                            "function {:?} contains duplicate local source file id {id:?}",
                            image.id
                        )));
                    }
                    source_groups.entry(id.to_owned()).or_default().push(key);
                }
            }
        }

        let mut source_groups = source_groups.into_iter().collect::<Vec<_>>();
        source_groups.sort_by(|left, right| left.0.cmp(&right.0));
        let reserved_source_ids = source_groups
            .iter()
            .map(|(local_id, _)| local_id.clone())
            .collect::<HashSet<_>>();
        let mut assigned_source_ids = HashSet::new();

        for (local_id, mut entries) in source_groups {
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let Some(first_key) = entries.first() else {
                continue;
            };
            let first = self
                .source_files
                .get(first_key)
                .ok_or_else(|| DebuggerError::new("indexed source file disappeared"))?;
            let collides = entries.iter().skip(1).any(|key| {
                let Some(candidate) = self.source_files.get(key) else {
                    return true;
                };
                !same_source_file_identity(candidate, first)
            });
            if collides {
                for key in entries {
                    let canonical_id = unique_qualified_source_id(
                        &key.0,
                        &local_id,
                        &reserved_source_ids,
                        &mut assigned_source_ids,
                    )?;
                    let file = self
                        .source_files
                        .get_mut(&key)
                        .ok_or_else(|| DebuggerError::new("indexed source file disappeared"))?;
                    file.canonical_id = canonical_id;
                }
            } else if !assigned_source_ids.insert(local_id.clone()) {
                return Err(DebuggerError::new(format!(
                    "canonical SourceId collision for local source id {local_id:?}"
                )));
            }
        }

        for image in module.functions.values() {
            let identity = module_function_identity(image).ok_or_else(|| {
                DebuggerError::new(format!(
                    "function {:?} has incomplete or invalid code-generation/cache identity",
                    image.id
                ))
            })?;
            let code_generation = identity.code_generation.clone();
            self.module_generations.insert(image.id.clone(), identity);

            let instruction_offsets = image
                .artifact
                .instructions
                .iter()
                .map(|instruction| instruction.offset)
                .collect::<HashSet<_>>();
            let locations = image
                .artifact
                .source_map
                .as_ref()
                .and_then(|map| map.get("locations"))
                .and_then(JsonValue::as_array);
            if let Some(locations) = locations {
                for record in locations {
                    let offset = record
                        .get("offset")
                        .and_then(JsonValue::as_u64)
                        .and_then(|value| u32::try_from(value).ok())
                        .ok_or_else(|| {
                            DebuggerError::new(format!(
                                "function {:?} contains an invalid source-map instruction offset",
                                image.id
                            ))
                        })?;
                    if !instruction_offsets.contains(&offset) {
                        return Err(DebuggerError::new(format!(
                            "function {:?} source map references non-instruction offset {offset}",
                            image.id
                        )));
                    }
                    let source = self.parse_source_location(&image.id, record.get("source"));
                    if let Some(source) =
                        source.filter(|item| item.origin == "user" && item.source_id.is_some())
                    {
                        self.source_records.push(SourceRecord {
                            function_id: image.id.clone(),
                            location: source,
                            code_generation: code_generation.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn parse_source_location(
        &self,
        function_id: &str,
        value: Option<&JsonValue>,
    ) -> Option<SourceLocation> {
        let value = value?;
        let origin = value.get("origin")?.as_str()?.to_owned();
        let local_source_id = value
            .get("file")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let source_file = local_source_id
            .as_ref()
            .and_then(|id| self.source_files.get(&(function_id.to_owned(), id.clone())));
        let source_id = source_file.map(|file| file.canonical_id.clone());
        let start = parse_position(value.get("start"));
        let end = parse_position(value.get("end"));
        let reason = value
            .get("reason")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        match origin.as_str() {
            "user"
                if source_id.as_deref().is_some_and(valid_api_id)
                    && start.is_some()
                    && end.is_some() => {}
            "generated"
                if reason
                    .as_deref()
                    .is_some_and(|text| !text.is_empty() && text.chars().count() <= 512) => {}
            _ => return None,
        }
        let source_sha256 = source_file.and_then(|file| file.sha256.clone());
        let source_path = source_file.map(|file| file.path.clone());
        let source_language = source_file.map(|file| file.language.clone());
        let scope_id = value
            .get("scope")
            .and_then(JsonValue::as_str)
            .filter(|id| valid_api_id(id))
            .map(str::to_owned);
        let mut binding_ids = value
            .get("bindings")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .filter(|id| valid_api_id(id))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        binding_ids.sort();
        binding_ids.dedup();
        let inline_chain = value
            .get("inline_chain")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .take(64)
                    .filter_map(|item| {
                        let function = item.get("function").and_then(JsonValue::as_str)?;
                        let local_file = item.get("file").and_then(JsonValue::as_str)?;
                        if !valid_api_id(function) {
                            return None;
                        }
                        let file = self
                            .source_files
                            .get(&(function_id.to_owned(), local_file.to_owned()))?
                            .canonical_id
                            .clone();
                        Some(InlineFrame {
                            function: function.to_owned(),
                            file,
                            start: parse_position(item.get("start"))?,
                            end: parse_position(item.get("end"))?,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Some(SourceLocation {
            origin,
            source_id,
            source_path,
            source_language,
            source_sha256,
            start,
            end,
            reason,
            scope_id,
            binding_ids,
            inline_chain,
        })
    }

    /// Registers a breakpoint before or during execution on the owner thread.
    pub fn set_breakpoint(
        &mut self,
        source_id: impl Into<String>,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        generation: Option<CodeGeneration>,
    ) -> Result<Breakpoint, DebuggerError> {
        self.ensure_owner()?;
        if self.state != SessionState::Created {
            return Err(DebuggerError::new(
                "direct breakpoint changes are only available before execution; use DebuggerHandle while running",
            ));
        }
        self.create_breakpoint(source_id.into(), line, column, sha256, generation)
    }

    /// Performs this debugger operation on the owning execution.
    pub fn remove_breakpoint(&mut self, id: &str) -> Result<bool, DebuggerError> {
        self.ensure_owner()?;
        if self.state != SessionState::Created {
            return Err(DebuggerError::new(
                "direct breakpoint changes are only available before execution; use DebuggerHandle while running",
            ));
        }
        Ok(self.breakpoints.remove(id).is_some())
    }

    /// Performs this debugger operation on the owning execution.
    pub fn list_breakpoints(&self) -> Result<Vec<Breakpoint>, DebuggerError> {
        self.ensure_owner()?;
        Ok(self.breakpoints.values().cloned().collect())
    }

    /// Returns the canonical source identities indexed from this executable module.
    pub fn source_files(&self) -> Result<Vec<DebugSourceFile>, DebuggerError> {
        self.ensure_owner()?;
        let mut sources = BTreeMap::<String, DebugSourceFile>::new();
        for file in self.source_files.values() {
            sources
                .entry(file.canonical_id.clone())
                .or_insert_with(|| DebugSourceFile {
                    source_id: file.canonical_id.clone(),
                    path: file.path.clone(),
                    language: file.language.clone(),
                    sha256: file.sha256.clone(),
                });
        }
        for file in self.native_source_files.values() {
            sources
                .entry(file.source_id.clone())
                .or_insert_with(|| file.clone());
        }
        Ok(sources.into_values().collect())
    }

    /// Requests a cooperative pause from the owner thread before execution starts.
    pub fn request_pause(&mut self) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if self.state != SessionState::Created {
            return Err(DebuggerError::new(
                "use DebuggerHandle to request a pause during execution",
            ));
        }
        self.pause_requested = true;
        Ok(())
    }

    fn create_breakpoint(
        &mut self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        requested_sha: Option<String>,
        requested_generation: Option<CodeGeneration>,
    ) -> Result<Breakpoint, DebuggerError> {
        if !valid_api_id(&source_id) {
            return Err(DebuggerError::new(
                "source id does not satisfy the Debugger API v1 id contract",
            ));
        }
        if line == 0 {
            return Err(DebuggerError::new(
                "source line numbers are one-based and must be positive",
            ));
        }
        let source_file = self
            .source_files
            .values()
            .find(|file| file.canonical_id == source_id);
        let native_source_file = self.native_source_files.get(&source_id);
        let mut verified = source_file.is_some() || native_source_file.is_some();
        let mut message = if verified {
            None
        } else {
            Some("unknown source file".to_owned())
        };
        if let Some(digest) = requested_sha.as_deref() {
            let valid = digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            if !valid {
                verified = false;
                message = Some("source digest must be lowercase SHA-256 hex".to_owned());
            } else if source_file
                .and_then(|file| file.sha256.as_deref())
                .or_else(|| native_source_file.and_then(|file| file.sha256.as_deref()))
                != Some(digest)
            {
                verified = false;
                message = Some("source digest does not match loaded source".to_owned());
            }
        }

        let matching = self.source_records.iter().find(|record| {
            let location = &record.location;
            location.origin == "user"
                && location.source_id.as_deref() == Some(source_id.as_str())
                && location.start.is_some_and(|start| {
                    start.line == line && column.is_none_or(|value| value == start.column)
                })
                && requested_generation
                    .as_ref()
                    .is_none_or(|wanted| &record.code_generation == wanted)
        });
        if matching.is_none() && verified {
            verified = false;
            message = Some(if requested_generation.is_some() {
                "no executable source location matches this line/column and code generation"
                    .to_owned()
            } else {
                "no executable source location matches this line/column".to_owned()
            });
        }

        // An omitted code-generation filter is a source-level breakpoint and
        // must remain portable across interpreter/native generations. Inferring
        // the first matching record here would silently pin it to whichever
        // backend happened to register its source map first.
        let generation = requested_generation;
        let id = format!("bp-{}", self.next_breakpoint_id);
        self.next_breakpoint_id = self
            .next_breakpoint_id
            .checked_add(1)
            .ok_or_else(|| DebuggerError::new("breakpoint identity space exhausted"))?;
        let breakpoint = Breakpoint {
            id: id.clone(),
            source_id,
            source_sha256: requested_sha
                .or_else(|| source_file.and_then(|file| file.sha256.clone()))
                .or_else(|| native_source_file.and_then(|file| file.sha256.clone())),
            code_generation: generation,
            line,
            column,
            verified,
            message,
        };
        self.breakpoints.insert(id, breakpoint.clone());
        Ok(breakpoint)
    }

    pub(super) fn activate(&mut self) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if self.state != SessionState::Created {
            return Err(DebuggerError::new(
                "debugger session can only be executed once",
            ));
        }
        self.state = SessionState::Running;
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn finish(&mut self, heap: &mut Heap) -> Result<(), DebuggerError> {
        let cleanup = self.release_object_handles(heap);
        self.state = SessionState::Finished;
        self.active.store(false, Ordering::Release);
        self.finished.store(true, Ordering::Release);
        self.last_instruction.clear();
        self.reject_pending_commands();
        cleanup
    }

    /// Detaches the debugger without changing the independent execution-finished signal.
    fn detach(&mut self, heap: &mut Heap) -> Result<(), DebuggerError> {
        self.state = SessionState::Detached;
        self.step = None;
        self.pause_requested = false;
        self.breakpoints.clear();
        self.event = None;
        self.active.store(false, Ordering::Release);
        self.last_instruction.clear();
        let result = self.release_object_handles(heap);
        self.reject_pending_commands();
        result
    }

    fn reject_pending_commands(&mut self) {
        while let Some(command) = self
            .commands
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            let error = DebuggerError::new("debugger execution session has finished");
            match command {
                Command::Pause => {}
                Command::SetBreakpoint { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::RemoveBreakpoint { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::ListBreakpoints { reply } => {
                    let _ = reply.send(Err(error));
                }
                Command::Resume { reply } => {
                    let _ = reply.send(Err(error));
                }
                Command::Step { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::GetStack { reply } => {
                    let _ = reply.send(Err(error));
                }
                Command::GetScopes { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::GetVariables { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::EvaluateIdentifier { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::InspectObject { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Command::EventMessage { reply } => {
                    let _ = reply.send(Err(error));
                }
                Command::Detach { reply } => {
                    let _ = reply.send(Err(error));
                }
                #[cfg(test)]
                Command::CollectGarbageForTest { reply } => {
                    let _ = reply.send(Err(error));
                }
            }
        }
        // Closing the receiver prevents a request that raced with shutdown from
        // being queued after the final drain and waiting forever for a reply.
        self.commands.take();
    }

    fn release_object_handles(&mut self, heap: &mut Heap) -> Result<(), DebuggerError> {
        let mut first_error = None;
        for (_, handle) in self.object_handles.drain() {
            if let Err(error) = heap.release_host_handle(handle) {
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error {
            Err(error.into())
        } else {
            Ok(())
        }
    }

    pub(super) fn frame_exited(&mut self, frame_id: u64) {
        self.last_instruction.remove(&frame_id);
    }

    pub(super) fn before_instruction(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        callers: &[VmFrame],
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
    ) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        while let Some(command) = self
            .commands
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            self.process_command(heap, state, callers, current, current_location, command)?;
        }
        if self.state == SessionState::Detached {
            return Ok(());
        }

        let location = current_location
            .and_then(|item| self.parse_source_location(&current.image.id, item.source.as_ref()));
        let key = location
            .as_ref()
            .and_then(|item| source_key(&current.image.id, item));
        let previous = self
            .last_instruction
            .insert(current.id, (current.pc, key.clone()));
        let previous_key = previous
            .as_ref()
            .and_then(|(_, previous_key)| previous_key.as_ref());
        let loop_reentry = previous
            .as_ref()
            .is_some_and(|(previous_pc, _)| current.pc <= *previous_pc);
        let stepping_same_source_line = self.step.as_ref().is_some_and(|step| {
            key.as_ref()
                .zip(step.base_key.as_ref())
                .is_some_and(|(current, base)| same_source_file_line(current, base))
        });
        let stop_reason = if self.pause_requested {
            self.pause_requested = false;
            Some(("pause", None))
        } else if !stepping_same_source_line
            && self.matches_breakpoint(
                &current.image.id,
                location.as_ref(),
                if loop_reentry { None } else { previous_key },
            )
        {
            Some(("breakpoint", None))
        } else if let Some(step) = self.step.as_ref() {
            let depth = state.call_stack.len();
            let source_changed = key.as_ref().is_some_and(|current| {
                step.base_key
                    .as_ref()
                    .is_none_or(|base| !same_source_line(current, base))
            });
            let should_stop = match step.mode {
                StepMode::Into => source_changed,
                StepMode::Over => depth <= step.base_depth && source_changed,
                StepMode::Out => depth < step.base_depth && source_changed,
            };
            if should_stop {
                Some(("step", None))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((reason, description)) = stop_reason {
            self.step = None;
            let event = StoppedEvent {
                reason: reason.to_owned(),
                frame_id: frame_id(current),
                location,
                description,
            };
            self.stop_with_event(DebuggerEvent::Stopped(event));
        }
        self.wait_while_paused(heap, state, callers, current, current_location)
    }

    pub(super) fn on_exception(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        callers: &[VmFrame],
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
        value: Value,
    ) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if self.state == SessionState::Detached {
            return Ok(());
        }
        let location = current_location
            .and_then(|item| self.parse_source_location(&current.image.id, item.source.as_ref()));
        let event = ExceptionEvent {
            value: self.debug_value(heap, value)?,
            frame_id: frame_id(current),
            location,
            caught: false,
        };
        self.step = None;
        self.stop_with_event(DebuggerEvent::Exception(event));
        self.wait_while_paused(heap, state, callers, current, current_location)
    }

    fn stop_with_event(&mut self, event: DebuggerEvent) {
        self.event = Some(event.clone());
        self.state = SessionState::Paused;
        let _ = self.event_sender.send(event);
    }

    fn wait_while_paused(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        callers: &[VmFrame],
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
    ) -> Result<(), DebuggerError> {
        while self.state == SessionState::Paused {
            let command = self.commands.as_ref().map(Receiver::recv);
            match command {
                Some(Ok(command)) => {
                    self.process_command(heap, state, callers, current, current_location, command)?
                }
                Some(Err(_)) | None => {
                    self.state = SessionState::Detached;
                    self.active.store(false, Ordering::Release);
                    self.last_instruction.clear();
                    self.release_object_handles(heap)?;
                }
            }
        }
        Ok(())
    }

    fn process_command(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        callers: &[VmFrame],
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
        command: Command,
    ) -> Result<(), DebuggerError> {
        match command {
            Command::Pause => {
                if self.state == SessionState::Running {
                    self.pause_requested = true;
                }
            }
            Command::SetBreakpoint {
                source_id,
                line,
                column,
                sha256,
                code_generation,
                reply,
            } => {
                let result =
                    self.create_breakpoint(source_id, line, column, sha256, code_generation);
                let _ = reply.send(result);
            }
            Command::RemoveBreakpoint { id, reply } => {
                let _ = reply.send(Ok(self.breakpoints.remove(&id).is_some()));
            }
            Command::ListBreakpoints { reply } => {
                let _ = reply.send(Ok(self.breakpoints.values().cloned().collect()));
            }
            Command::Resume { reply } => {
                let result = self.resume_from_pause(heap);
                let _ = reply.send(result);
            }
            Command::Step { mode, reply } => {
                let result = self.begin_step(heap, state, current, current_location, mode);
                let _ = reply.send(result);
            }
            Command::GetStack { reply } => {
                let result = if self.state == SessionState::Paused {
                    self.execution_stack_snapshot(state)
                } else {
                    Err(DebuggerError::new(
                        "call-stack inspection requires a paused execution",
                    ))
                };
                let _ = reply.send(result);
            }
            Command::GetScopes {
                frame_id: requested,
                reply,
            } => {
                let result = if requested.starts_with("native-frame-") {
                    self.native_scopes(heap, state, &requested)
                } else if find_frame(callers, current, current_location, &requested).is_some() {
                    self.scopes(heap, callers, current, current_location, &requested)
                } else {
                    self.interpreter_scopes_from_state(heap, state, &requested)
                };
                let _ = reply.send(result);
            }
            Command::GetVariables {
                frame_id: requested,
                scope_id,
                reply,
            } => {
                let scopes = if requested.starts_with("native-frame-") {
                    self.native_scopes(heap, state, &requested)
                } else if find_frame(callers, current, current_location, &requested).is_some() {
                    self.scopes(heap, callers, current, current_location, &requested)
                } else {
                    self.interpreter_scopes_from_state(heap, state, &requested)
                };
                let result = scopes.and_then(|scopes| {
                    scopes
                        .into_iter()
                        .find(|scope| scope.id == scope_id)
                        .map(|scope| scope.variables)
                        .ok_or_else(|| DebuggerError::new("unknown lexical scope"))
                });
                let _ = reply.send(result);
            }
            Command::EvaluateIdentifier {
                frame_id: requested,
                identifier,
                reply,
            } => {
                let scopes = if requested.starts_with("native-frame-") {
                    self.native_scopes(heap, state, &requested)
                } else if find_frame(callers, current, current_location, &requested).is_some() {
                    self.scopes(heap, callers, current, current_location, &requested)
                } else {
                    self.interpreter_scopes_from_state(heap, state, &requested)
                };
                let result = scopes.and_then(|scopes| {
                    scopes
                        .into_iter()
                        .flat_map(|scope| scope.variables)
                        .find(|variable| {
                            variable.binding_id == identifier || variable.name == identifier
                        })
                        .map(|variable| variable.value)
                        .ok_or_else(|| {
                            DebuggerError::new("identifier is not available in the selected frame")
                        })
                });
                let _ = reply.send(result);
            }
            Command::InspectObject {
                object_id,
                limit,
                reply,
            } => {
                let result = self.inspect(heap, &object_id, limit);
                let _ = reply.send(result);
            }
            Command::EventMessage { reply } => {
                let _ = reply.send(Ok(self.event.clone()));
            }
            Command::Detach { reply } => {
                let result = self.detach(heap);
                let _ = reply.send(result);
            }
            #[cfg(test)]
            Command::CollectGarbageForTest { reply } => {
                let result = heap.collect().map(|_| ()).map_err(DebuggerError::from);
                let _ = reply.send(result);
            }
        }
        Ok(())
    }

    fn resume_from_pause(&mut self, heap: &mut Heap) -> Result<(), DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new("execution is not paused"));
        }
        self.release_object_handles(heap)?;
        self.step = None;
        self.event = None;
        self.state = SessionState::Running;
        Ok(())
    }

    fn begin_step(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
        mode: StepMode,
    ) -> Result<(), DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new("execution is not paused"));
        }
        self.release_object_handles(heap)?;
        let location = current_location
            .and_then(|item| self.parse_source_location(&current.image.id, item.source.as_ref()));
        self.step = Some(StepRequest {
            mode,
            base_depth: state.call_stack.len(),
            base_key: location
                .as_ref()
                .and_then(|item| source_key(&current.image.id, item)),
        });
        self.event = None;
        self.state = SessionState::Running;
        Ok(())
    }

    fn matches_breakpoint(
        &self,
        function_id: &str,
        location: Option<&SourceLocation>,
        previous_key: Option<&SourceKey>,
    ) -> bool {
        let Some(location) = location else {
            return false;
        };
        let Some(source_id) = location.source_id.as_deref() else {
            return false;
        };
        let Some(start) = location.start else {
            return false;
        };
        self.breakpoints.values().any(|breakpoint| {
            breakpoint.verified
                && breakpoint.source_id == source_id
                && breakpoint.line == start.line
                && breakpoint
                    .column
                    .is_none_or(|column| column == start.column)
                && breakpoint
                    .source_sha256
                    .as_ref()
                    .is_none_or(|sha| location.source_sha256.as_ref() == Some(sha))
                && breakpoint
                    .code_generation
                    .as_ref()
                    .is_none_or(|generation| {
                        self.source_records.iter().any(|record| {
                            record.function_id == function_id
                                && record.location == *location
                                && &record.code_generation == generation
                        })
                    })
                && previous_key.is_none_or(|previous| {
                    previous.function_id != function_id
                        || previous.source_id != source_id
                        || previous.line != start.line
                        || breakpoint
                            .column
                            .is_some_and(|column| column != previous.column)
                })
        })
    }

    fn native_location(&self, function_id: u64, offset: u32) -> Option<SourceLocation> {
        let ranges = &self.native_functions.get(&function_id)?.source_ranges;
        let index = native_source_range_index(ranges, offset)?;
        Some(ranges[index].location.clone())
    }

    fn native_function_for_frame(
        &self,
        frame: &super::ActiveExecutionFrame,
    ) -> Option<&NativeDebugFunction> {
        let function_id = frame
            .snapshot
            .function_id
            .strip_prefix("native:")?
            .parse::<u64>()
            .ok()?;
        self.native_functions.get(&function_id)
    }

    fn execution_stack_snapshot(
        &self,
        state: &ExecutionState,
    ) -> Result<Vec<StackFrameSnapshot>, DebuggerError> {
        let active = state
            .exception_frames
            .as_deref()
            .unwrap_or(&state.call_stack);
        let mut result = Vec::with_capacity(active.len());
        for frame in active.iter().rev() {
            match frame.snapshot.kind {
                super::ExecutionFrameKind::Interpreter => {
                    let generation = self
                        .module_generations
                        .get(&frame.snapshot.function_id)
                        .map(|identity| identity.code_generation.clone())
                        .unwrap_or_else(|| CodeGeneration {
                            id: "interpreter-unmapped".to_owned(),
                            version: "unknown".to_owned(),
                        });
                    let (location, scope_ids) =
                        if let Some((image, offset)) = &frame.interpreter_location {
                            let instruction = image.location(*offset);
                            let location = instruction.as_ref().and_then(|item| {
                                self.parse_source_location(
                                    &frame.snapshot.function_id,
                                    item.source.as_ref(),
                                )
                            });
                            let mut scopes = instruction
                                .into_iter()
                                .flat_map(|item| item.lexical_scopes.clone())
                                .filter_map(|scope| {
                                    scope
                                        .get("id")
                                        .and_then(JsonValue::as_str)
                                        .filter(|id| valid_api_id(id))
                                        .map(str::to_owned)
                                })
                                .collect::<Vec<_>>();
                            scopes.sort();
                            scopes.dedup();
                            (location, scopes)
                        } else {
                            (None, Vec::new())
                        };
                    result.push(StackFrameSnapshot {
                        id: frame
                            .vm_frame_id
                            .map(|id| format!("frame-{id}"))
                            .unwrap_or_else(|| format!("execution-frame-{}", frame.id)),
                        function_id: frame.snapshot.function_id.clone(),
                        function_name: frame.snapshot.function_name.clone(),
                        code_generation: generation,
                        location,
                        scope_ids,
                        backend: "interpreter".to_owned(),
                    });
                }
                super::ExecutionFrameKind::Native => {
                    let function = self.native_function_for_frame(frame);
                    let function_id = frame
                        .snapshot
                        .function_id
                        .strip_prefix("native:")
                        .and_then(|id| id.parse::<u64>().ok());
                    let mapped_native_location = function_id
                        .zip(frame.native_offset)
                        .and_then(|(id, offset)| self.native_location(id, offset));
                    let location = mapped_native_location.clone().or_else(|| {
                        frame
                            .caller_function_id
                            .as_deref()
                            .zip(frame.snapshot.location.as_ref())
                            .and_then(|(caller_id, item)| {
                                self.parse_source_location(caller_id, item.source.as_ref())
                            })
                    });
                    // A caller call-site fallback is trace metadata only. Its
                    // scope/binding identities belong to the interpreter frame
                    // and must never be advertised as native-local inspection.
                    let mut scope_ids = mapped_native_location
                        .as_ref()
                        .and_then(|item| item.scope_id.clone())
                        .into_iter()
                        .collect::<Vec<_>>();
                    if mapped_native_location
                        .as_ref()
                        .is_some_and(|item| !item.binding_ids.is_empty())
                        && scope_ids.is_empty()
                    {
                        scope_ids.push("native-locals".to_owned());
                    }
                    result.push(StackFrameSnapshot {
                        id: format!("native-frame-{}", frame.id),
                        function_id: frame.snapshot.function_id.clone(),
                        function_name: function
                            .map(|item| item.function_name.clone())
                            .unwrap_or_else(|| frame.snapshot.function_name.clone()),
                        code_generation: function
                            .map(|item| item.code_generation.clone())
                            .unwrap_or_else(|| CodeGeneration {
                                id: "native-unmapped".to_owned(),
                                version: "unknown".to_owned(),
                            }),
                        location,
                        scope_ids,
                        backend: function
                            .map(|item| item.backend.clone())
                            .unwrap_or_else(|| "native".to_owned()),
                    });
                }
                super::ExecutionFrameKind::HostCallback => {
                    let location = frame
                        .caller_function_id
                        .as_deref()
                        .zip(frame.snapshot.location.as_ref())
                        .and_then(|(caller_id, item)| {
                            self.parse_source_location(caller_id, item.source.as_ref())
                        });
                    result.push(StackFrameSnapshot {
                        id: format!("host-frame-{}", frame.id),
                        function_id: frame.snapshot.function_id.clone(),
                        function_name: frame.snapshot.function_name.clone(),
                        code_generation: CodeGeneration {
                            id: "host-callback".to_owned(),
                            version: "1".to_owned(),
                        },
                        location,
                        scope_ids: Vec::new(),
                        backend: "host-callback".to_owned(),
                    });
                }
            }
        }
        Ok(result)
    }

    fn native_scopes(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        requested_frame: &str,
    ) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new(
                "scope inspection requires a paused execution",
            ));
        }
        let active = state
            .exception_frames
            .as_deref()
            .unwrap_or(&state.call_stack);
        let frame = active
            .iter()
            .find(|frame| format!("native-frame-{}", frame.id) == requested_frame)
            .ok_or_else(|| DebuggerError::new("unknown native stack frame"))?;
        let native_token = frame
            .native_frame_token
            .ok_or_else(|| DebuggerError::new("native frame has no active root token"))?;
        let function = self
            .native_function_for_frame(frame)
            .cloned()
            .ok_or_else(|| DebuggerError::new("native debug metadata is unavailable"))?;
        let location = frame
            .native_offset
            .and_then(|offset| self.native_location(function.function_id, offset));
        let Some(location) = location else {
            return Ok(Vec::new());
        };
        if location.binding_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut variables = Vec::with_capacity(location.binding_ids.len());
        for binding_id in &location.binding_ids {
            let binding = function.bindings.iter().find(|item| item.id == *binding_id);
            let (availability, value) = if let Some(slot) = binding.and_then(|item| item.root_slot)
            {
                match heap.native_frame_root(native_token, slot) {
                    Ok(value) => ("available".to_owned(), self.debug_value(heap, value)?),
                    Err(_) => ("unavailable".to_owned(), unavailable_value()),
                }
            } else {
                ("unavailable".to_owned(), unavailable_value())
            };
            variables.push(VariableSnapshot {
                binding_id: binding_id.clone(),
                name: binding
                    .map(|item| item.name.clone())
                    .unwrap_or_else(|| binding_id.clone()),
                mutable: binding.is_some_and(|item| item.mutable),
                availability,
                value,
            });
        }
        Ok(vec![ScopeSnapshot {
            id: location
                .scope_id
                .clone()
                .unwrap_or_else(|| "native-locals".to_owned()),
            name: "Native locals".to_owned(),
            parent_id: None,
            source_location: Some(location),
            variables,
        }])
    }

    pub(super) fn before_native_instruction(
        &mut self,
        heap: &mut Heap,
        state: &mut ExecutionState,
        native_token: NativeFrameToken,
        function_id: u64,
        safepoint_id: u32,
        native_offset: u32,
    ) -> Result<(), DebuggerError> {
        self.ensure_owner()?;
        if self.state == SessionState::Detached {
            return Ok(());
        }
        let frame = state.call_stack.last_mut().ok_or_else(|| {
            DebuggerError::new("native debugger poll has no active execution frame")
        })?;
        if frame.snapshot.kind != super::ExecutionFrameKind::Native
            || frame.native_frame_token != Some(native_token)
            || frame.snapshot.function_id != format!("native:{function_id}")
        {
            return Err(DebuggerError::new(
                "native debugger poll does not match the active native frame",
            ));
        }
        if heap.native_frame_function_id(native_token)? != function_id {
            return Err(DebuggerError::new(
                "native debugger poll function identity differs from its OGM-65 frame descriptor",
            ));
        }
        if let Some(function) = self.native_functions.get(&function_id) {
            let point = function
                .safepoints
                .iter()
                .find(|point| {
                    point.safepoint_id == safepoint_id && point.native_offset == native_offset
                })
                .ok_or_else(|| {
                    DebuggerError::new(
                        "native debugger poll does not match the registered root safepoint and code offset",
                    )
                })?;
            let actual_live_slots = heap.native_safepoint_slots(native_token, safepoint_id)?;
            if actual_live_slots != point.expected_live_slots.as_slice() {
                return Err(DebuggerError::new(
                    "native debugger metadata live-slot set differs from the active OGM-65 root map",
                ));
            }
        }
        frame.native_offset = Some(native_offset);
        let frame_id = frame.id;
        let function_name = frame.snapshot.function_name.clone();
        let location = self.native_location(function_id, native_offset);
        let key = location
            .as_ref()
            .and_then(|item| source_key(&format!("native:{function_id}"), item));
        let previous = self
            .last_instruction
            .insert(frame_id, (native_offset as usize, key.clone()));
        // A backward native-PC edge re-enters source code, even when a
        // tight loop reaches the exact same safepoint offset again.
        // Match the interpreter's loop-reentry breakpoint semantics.
        let loop_reentry = previous
            .as_ref()
            .is_some_and(|(previous_offset, _)| (native_offset as usize) <= *previous_offset);
        let previous_key = if loop_reentry {
            None
        } else {
            previous.as_ref().and_then(|(_, key)| key.as_ref())
        };
        let stepping_same_source_line = self.step.as_ref().is_some_and(|step| {
            key.as_ref()
                .zip(step.base_key.as_ref())
                .is_some_and(|(current, base)| same_source_file_line(current, base))
        });
        let stop_reason = if self.pause_requested {
            self.pause_requested = false;
            Some("pause")
        } else if !stepping_same_source_line
            && self.matches_breakpoint(
                &format!("native:{function_id}"),
                location.as_ref(),
                previous_key,
            )
        {
            Some("breakpoint")
        } else if let Some(step) = self.step.as_ref() {
            let source_changed = key.as_ref().is_some_and(|current| {
                step.base_key
                    .as_ref()
                    .is_none_or(|base| !same_source_line(current, base))
            });
            let depth = state.call_stack.len();
            let should_stop = match step.mode {
                StepMode::Into => source_changed,
                StepMode::Over => depth <= step.base_depth && source_changed,
                StepMode::Out => depth < step.base_depth && source_changed,
            };
            should_stop.then_some("step")
        } else {
            None
        };
        if let Some(reason) = stop_reason {
            self.step = None;
            self.stop_with_event(DebuggerEvent::Stopped(StoppedEvent {
                reason: reason.to_owned(),
                frame_id: format!("native-frame-{frame_id}"),
                location,
                description: Some(function_name),
            }));
        }
        self.wait_while_native_paused(heap, state)
    }

    fn wait_while_native_paused(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
    ) -> Result<(), DebuggerError> {
        while self.state == SessionState::Paused {
            let command = self.commands.as_ref().map(Receiver::recv);
            match command {
                Some(Ok(Command::Pause)) => self.pause_requested = true,
                Some(Ok(Command::SetBreakpoint {
                    source_id,
                    line,
                    column,
                    sha256,
                    code_generation,
                    reply,
                })) => {
                    let _ = reply.send(self.create_breakpoint(
                        source_id,
                        line,
                        column,
                        sha256,
                        code_generation,
                    ));
                }
                Some(Ok(Command::RemoveBreakpoint { id, reply })) => {
                    let _ = reply.send(Ok(self.breakpoints.remove(&id).is_some()));
                }
                Some(Ok(Command::ListBreakpoints { reply })) => {
                    let _ = reply.send(Ok(self.breakpoints.values().cloned().collect()));
                }
                Some(Ok(Command::Resume { reply })) => {
                    let _ = reply.send(self.resume_from_pause(heap));
                }
                Some(Ok(Command::Step { mode, reply })) => {
                    let result = self.begin_native_step(heap, state, mode);
                    let _ = reply.send(result);
                }
                Some(Ok(Command::GetStack { reply })) => {
                    let result = self.execution_stack_snapshot(state);
                    let _ = reply.send(result);
                }
                Some(Ok(Command::GetScopes { frame_id, reply })) => {
                    let result = if frame_id.starts_with("native-frame-") {
                        self.native_scopes(heap, state, &frame_id)
                    } else if frame_id.starts_with("frame-") {
                        self.interpreter_scopes_from_state(heap, state, &frame_id)
                    } else {
                        Ok(Vec::new())
                    };
                    let _ = reply.send(result);
                }
                Some(Ok(Command::GetVariables {
                    frame_id,
                    scope_id,
                    reply,
                })) => {
                    let scopes = if frame_id.starts_with("native-frame-") {
                        self.native_scopes(heap, state, &frame_id)
                    } else {
                        self.interpreter_scopes_from_state(heap, state, &frame_id)
                    };
                    let result = scopes.and_then(|scopes| {
                        scopes
                            .into_iter()
                            .find(|scope| scope.id == scope_id)
                            .map(|scope| scope.variables)
                            .ok_or_else(|| DebuggerError::new("unknown native lexical scope"))
                    });
                    let _ = reply.send(result);
                }
                Some(Ok(Command::EvaluateIdentifier {
                    frame_id,
                    identifier,
                    reply,
                })) => {
                    let scopes = if frame_id.starts_with("native-frame-") {
                        self.native_scopes(heap, state, &frame_id)
                    } else {
                        self.interpreter_scopes_from_state(heap, state, &frame_id)
                    };
                    let result = scopes.and_then(|scopes| {
                        scopes
                            .into_iter()
                            .flat_map(|scope| scope.variables)
                            .find(|variable| {
                                variable.binding_id == identifier || variable.name == identifier
                            })
                            .map(|variable| variable.value)
                            .ok_or_else(|| {
                                DebuggerError::new(
                                    "identifier is not available in the selected native frame",
                                )
                            })
                    });
                    let _ = reply.send(result);
                }
                Some(Ok(Command::InspectObject {
                    object_id,
                    limit,
                    reply,
                })) => {
                    let _ = reply.send(self.inspect(heap, &object_id, limit));
                }
                Some(Ok(Command::EventMessage { reply })) => {
                    let _ = reply.send(Ok(self.event.clone()));
                }
                Some(Ok(Command::Detach { reply })) => {
                    let result = self.detach(heap);
                    let _ = reply.send(result);
                }
                #[cfg(test)]
                Some(Ok(Command::CollectGarbageForTest { reply })) => {
                    let _ = reply.send(heap.collect().map(|_| ()).map_err(DebuggerError::from));
                }
                Some(Err(_)) | None => {
                    self.state = SessionState::Detached;
                    self.active.store(false, Ordering::Release);
                    self.last_instruction.clear();
                    self.release_object_handles(heap)?;
                }
            }
        }
        Ok(())
    }

    fn begin_native_step(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        mode: StepMode,
    ) -> Result<(), DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new("execution is not paused"));
        }
        self.release_object_handles(heap)?;
        let active = state
            .call_stack
            .last()
            .ok_or_else(|| DebuggerError::new("native step has no active frame"))?;
        let function_id = active
            .snapshot
            .function_id
            .strip_prefix("native:")
            .and_then(|id| id.parse::<u64>().ok());
        let base_key = function_id
            .zip(active.native_offset)
            .and_then(|(id, offset)| self.native_location(id, offset))
            .as_ref()
            .and_then(|location| {
                function_id.and_then(|id| source_key(&format!("native:{id}"), location))
            });
        self.step = Some(StepRequest {
            mode,
            base_depth: state.call_stack.len(),
            base_key,
        });
        self.event = None;
        self.state = SessionState::Running;
        Ok(())
    }

    fn scopes(
        &mut self,
        heap: &mut Heap,
        callers: &[VmFrame],
        current: &VmFrame,
        current_location: Option<&InstructionLocation>,
        requested_frame: &str,
    ) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new(
                "scope inspection requires a paused execution",
            ));
        }
        let (frame, location) = find_frame(callers, current, current_location, requested_frame)
            .ok_or_else(|| DebuggerError::new("unknown stack frame"))?;
        let Some(location) = location else {
            return Ok(Vec::new());
        };
        let inspection = FrameInspection {
            image: &frame.image,
            activation: frame.activation,
            registers: &frame.registers,
        };
        self.scopes_for_inspection(heap, &inspection, &location)
    }

    fn scopes_for_inspection(
        &mut self,
        heap: &mut Heap,
        frame: &FrameInspection<'_>,
        location: &InstructionLocation,
    ) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        let source_location = self.parse_source_location(&frame.image.id, location.source.as_ref());
        let mut result = Vec::new();
        for scope in &location.lexical_scopes {
            let Some(id) = scope.get("id").and_then(JsonValue::as_str) else {
                continue;
            };
            if !valid_api_id(id) {
                continue;
            }
            let parent_id = scope
                .get("parent")
                .and_then(JsonValue::as_str)
                .filter(|parent| valid_api_id(parent))
                .map(str::to_owned);
            let mut binding_ids = scope
                .get("bindings")
                .and_then(JsonValue::as_array)
                .map(|bindings| {
                    bindings
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .filter(|binding| valid_api_id(binding))
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            if parent_id.is_none()
                && let Some(captures) = frame
                    .image
                    .artifact
                    .manifest
                    .pointer("/metadata/environment/captures")
                    .and_then(JsonValue::as_array)
            {
                binding_ids.extend(captures.iter().filter_map(|capture| {
                    capture
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .filter(|capture_id| valid_api_id(capture_id))
                        .map(str::to_owned)
                }));
            }
            binding_ids.sort();
            binding_ids.dedup();

            let mut variables = Vec::with_capacity(binding_ids.len());
            for binding in &binding_ids {
                variables.push(self.variable_snapshot(heap, frame, location, binding)?);
            }
            result.push(ScopeSnapshot {
                id: id.to_owned(),
                name: "Locals".to_owned(),
                parent_id,
                source_location: source_location.clone(),
                variables,
            });
        }
        Ok(result)
    }

    fn interpreter_scopes_from_state(
        &mut self,
        heap: &mut Heap,
        state: &ExecutionState,
        requested_frame: &str,
    ) -> Result<Vec<ScopeSnapshot>, DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new(
                "scope inspection requires a paused execution",
            ));
        }
        let active = state
            .exception_frames
            .as_deref()
            .unwrap_or(&state.call_stack);
        let frame = active
            .iter()
            .find(|frame| {
                frame
                    .vm_frame_id
                    .is_some_and(|id| format!("frame-{id}") == requested_frame)
            })
            .ok_or_else(|| DebuggerError::new("unknown interpreter stack frame"))?;
        let Some(saved) = frame.debugger_frame.as_ref() else {
            return Err(DebuggerError::new(
                "interpreter frame inspection snapshot was not captured at a call boundary",
            ));
        };
        let Some((_, offset)) = frame.interpreter_location.as_ref() else {
            return Ok(Vec::new());
        };
        let Some(location) = saved.image.location(*offset) else {
            return Ok(Vec::new());
        };
        let inspection = FrameInspection {
            image: &saved.image,
            activation: saved.activation,
            registers: &saved.registers,
        };
        self.scopes_for_inspection(heap, &inspection, &location)
    }

    fn variable_snapshot(
        &mut self,
        heap: &mut Heap,
        frame: &FrameInspection<'_>,
        location: &InstructionLocation,
        binding_id: &str,
    ) -> Result<VariableSnapshot, DebuggerError> {
        let metadata = frame.image.artifact.manifest.get("metadata");
        let binding = metadata
            .and_then(|meta| meta.pointer("/environment/bindings"))
            .and_then(JsonValue::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(JsonValue::as_str) == Some(binding_id))
            });
        let capture = metadata
            .and_then(|meta| meta.pointer("/environment/captures"))
            .and_then(JsonValue::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(JsonValue::as_str) == Some(binding_id))
            });
        let descriptor = binding.or(capture);
        let raw_name = descriptor
            .and_then(|item| item.get("name"))
            .and_then(JsonValue::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(binding_id);
        let name = raw_name.chars().take(512).collect::<String>();
        let mutable = descriptor
            .and_then(|item| item.get("mutable"))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let value = self.read_binding(heap, frame, location, binding_id)?;
        let (availability, debug_value) = match value {
            Some(value) => ("available".to_owned(), self.debug_value(heap, value)?),
            None => ("unavailable".to_owned(), unavailable_value()),
        };
        Ok(VariableSnapshot {
            binding_id: binding_id.to_owned(),
            name,
            mutable,
            availability,
            value: debug_value,
        })
    }

    fn read_binding(
        &self,
        heap: &Heap,
        frame: &FrameInspection<'_>,
        location: &InstructionLocation,
        binding_id: &str,
    ) -> Result<Option<Value>, DebuggerError> {
        let Some(storage) = location
            .variable_locations
            .iter()
            .find(|item| item.get("binding").and_then(JsonValue::as_str) == Some(binding_id))
        else {
            return Ok(None);
        };
        let kind = storage
            .get("kind")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let index = storage
            .get("index")
            .and_then(JsonValue::as_u64)
            .and_then(|value| usize::try_from(value).ok());
        let value = match kind {
            "register" => {
                let Some(index) = index.and_then(|value| u16::try_from(value).ok()) else {
                    return Ok(None);
                };
                match frame.registers.get(index as usize) {
                    Some(RegisterValue::Value(value)) => Some(*value),
                    Some(RegisterValue::Cell(binding)) => {
                        match heap.load_binding(frame.activation.environment(), *binding) {
                            Ok(value) => Some(value),
                            Err(HeapError::UninitializedBinding) => None,
                            Err(error) => return Err(error.into()),
                        }
                    }
                    Some(RegisterValue::Uninitialized | RegisterValue::Token { .. }) | None => None,
                }
            }
            "capture" => {
                let Some(capture) = index.and_then(|value| frame.image.captures.get(value)) else {
                    return Ok(None);
                };
                match heap.load_binding(frame.activation.environment(), capture.alias_binding) {
                    Ok(value) => Some(value),
                    Err(HeapError::UninitializedBinding) => None,
                    Err(error) => return Err(error.into()),
                }
            }
            "local" | "environment" => {
                let register = frame.image.binding_registers.get(binding_id).copied();
                let binding =
                    register.and_then(|slot| frame.image.register_bindings.get(&slot).copied());
                let Some(binding) = binding else {
                    return Ok(None);
                };
                match heap.load_binding(frame.activation.environment(), binding) {
                    Ok(value) => Some(value),
                    Err(HeapError::UninitializedBinding) => None,
                    Err(error) => return Err(error.into()),
                }
            }
            _ => None,
        };
        Ok(value)
    }

    fn debug_value(&mut self, heap: &mut Heap, value: Value) -> Result<DebugValue, DebuggerError> {
        let (value_type, preview, truncated) = match value.value_type() {
            ValueType::Undefined => ("undefined", "undefined".to_owned(), false),
            ValueType::Null => ("null", "null".to_owned(), false),
            ValueType::Boolean => (
                "boolean",
                if value.as_boolean() == Some(true) {
                    "true"
                } else {
                    "false"
                }
                .to_owned(),
                false,
            ),
            ValueType::Number => (
                "number",
                super::format_number(value.as_number().unwrap_or(f64::NAN)),
                false,
            ),
            ValueType::String => {
                let units = heap.string_utf16(value)?;
                let (preview, truncated) = bounded_utf16_preview(units, MAX_PREVIEW_CHARS);
                ("string", preview, truncated)
            }
            ValueType::Object => ("object", "Object".to_owned(), false),
            ValueType::Function => ("function", "Function".to_owned(), false),
        };
        let object_id = if matches!(value.value_type(), ValueType::Object | ValueType::Function) {
            if self.object_handles.len() >= MAX_OBJECT_HANDLES {
                return Ok(DebugValue {
                    value_type: "unavailable".to_owned(),
                    preview: "<inspection handle limit reached>".to_owned(),
                    object_id: None,
                    availability: "unavailable".to_owned(),
                    truncated: false,
                });
            }
            let next_object_id = self
                .next_object_id
                .checked_add(1)
                .ok_or_else(|| DebuggerError::new("object identity space exhausted"))?;
            let id = format!("object-{}", self.next_object_id);
            let handle = heap.retain_host_value(value)?;
            self.next_object_id = next_object_id;
            self.object_handles.insert(id.clone(), handle);
            Some(id)
        } else {
            None
        };
        Ok(DebugValue {
            value_type: value_type.to_owned(),
            preview,
            object_id,
            availability: "available".to_owned(),
            truncated,
        })
    }

    fn inspect(
        &mut self,
        heap: &mut Heap,
        object_id: &str,
        limit: usize,
    ) -> Result<InspectedObject, DebuggerError> {
        if self.state != SessionState::Paused {
            return Err(DebuggerError::new(
                "object inspection requires a paused execution",
            ));
        }
        if limit > MAX_INSPECTION_PROPERTIES {
            return Err(DebuggerError::new(
                "inspection limit must be between 0 and 128",
            ));
        }
        let handle = self
            .object_handles
            .get(object_id)
            .copied()
            .ok_or_else(|| DebuggerError::new("unknown or expired inspection reference"))?;
        let object = heap.resolve_host_handle(handle)?;
        if !matches!(object.value_type(), ValueType::Object | ValueType::Function) {
            return Err(DebuggerError::new(
                "inspection reference does not identify an object",
            ));
        }

        let scope = heap.open_scope()?;
        let result = (|| {
            heap.scope_root(scope, object)?;
            let (keys, truncated) = heap.own_property_keys_bounded(object, limit)?;
            let mut properties = Vec::with_capacity(keys.len());
            for key in &keys {
                let (name, _) = bounded_utf16_preview(heap.property_key_utf16(*key)?, 1024);
                if let Some(CompletePropertyDescriptor {
                    value,
                    writable,
                    enumerable,
                    configurable,
                }) = heap.get_own_property_descriptor(object, *key)?
                {
                    properties.push(InspectedProperty {
                        name,
                        value: self.debug_value(heap, value)?,
                        enumerable,
                        writable,
                        configurable,
                        is_accessor: false,
                    });
                }
            }
            Ok(InspectedObject {
                object_id: object_id.to_owned(),
                is_proxy: false,
                properties,
                truncated,
            })
        })();
        let close = heap.close_scope(scope);
        match result {
            Err(error) => {
                let _ = close;
                Err(error)
            }
            Ok(value) => {
                close?;
                Ok(value)
            }
        }
    }
}

fn frame_id(frame: &VmFrame) -> String {
    format!("frame-{}", frame.id)
}

fn bounded_utf16_preview(units: &[u16], max_chars: usize) -> (String, bool) {
    let mut end = 0;
    let mut chars = 0;
    while end < units.len() && chars < max_chars {
        let first = units[end];
        end += 1;
        if (0xD800..=0xDBFF).contains(&first)
            && units
                .get(end)
                .is_some_and(|next| (0xDC00..=0xDFFF).contains(next))
        {
            end += 1;
        }
        chars += 1;
    }
    (String::from_utf16_lossy(&units[..end]), end < units.len())
}

fn native_source_range_index(ranges: &[NativeDebugRange], offset: u32) -> Option<usize> {
    // validate_native_debug_function guarantees sorted, non-overlapping ranges.
    // partition_point finds the first range whose exclusive end is after offset.
    let index = ranges.partition_point(|range| range.end_offset <= offset);
    ranges
        .get(index)
        .filter(|range| range.start_offset <= offset)
        .map(|_| index)
}

fn validate_native_debug_function(
    function: &NativeDebugFunction,
    existing_sources: &BTreeMap<String, DebugSourceFile>,
) -> Result<(), DebuggerError> {
    if function.function_id == 0
        || function.function_name.is_empty()
        || function.function_name.chars().count() > 512
        || function.backend.is_empty()
        || function.backend.len() > 64
        || !function.backend.is_ascii()
        || function.target_triple.is_empty()
        || function.target_triple.len() > 128
        || !function.target_triple.is_ascii()
    {
        return Err(DebuggerError::new(
            "native debug function identity is invalid",
        ));
    }
    if !valid_api_id(&function.code_generation.id)
        || function.code_generation.version.is_empty()
        || function.code_generation.version.chars().count() > 128
    {
        return Err(DebuggerError::new(
            "native code-generation identity is invalid",
        ));
    }
    if function.source_files.len() > 1024
        || function.source_ranges.len() > 100_000
        || function.safepoints.len() > MAX_NATIVE_SAFEPOINTS
        || function.bindings.len() > 4096
    {
        return Err(DebuggerError::new(
            "native debug metadata exceeds its bounded limits",
        ));
    }

    let mut sources = BTreeMap::<&str, &DebugSourceFile>::new();
    for file in &function.source_files {
        if !valid_api_id(&file.source_id)
            || file.path.is_empty()
            || file.path.len() > 4096
            || !matches!(file.language.as_str(), "javascript" | "typescript" | "json")
            || !Path::new(&file.path).components().all(|component| {
                !matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
            || file.path.starts_with('/')
            || file.path.contains('\\')
            || file.path.contains(':')
            || file
                .path
                .split('/')
                .any(|part| part == ".." || part == "." || part.is_empty())
            || file
                .sha256
                .as_deref()
                .is_none_or(|digest| !valid_sha256(digest))
        {
            return Err(DebuggerError::new(format!(
                "native source file {:?} has invalid identity, path, language or digest",
                file.source_id
            )));
        }
        if sources.insert(&file.source_id, file).is_some() {
            return Err(DebuggerError::new(format!(
                "native debug function contains duplicate SourceId {:?}",
                file.source_id
            )));
        }
        if existing_sources
            .get(&file.source_id)
            .is_some_and(|existing| existing != file)
        {
            return Err(DebuggerError::new(format!(
                "native SourceId {:?} conflicts with an already registered source",
                file.source_id
            )));
        }
    }

    let mut previous_end = 0_u32;
    for (index, range) in function.source_ranges.iter().enumerate() {
        if range.start_offset >= range.end_offset
            || (index > 0 && range.start_offset < previous_end)
        {
            return Err(DebuggerError::new(
                "native source ranges must be non-empty, sorted and non-overlapping",
            ));
        }
        previous_end = range.end_offset;
        let location = &range.location;
        if location.origin != "user" {
            return Err(DebuggerError::new(
                "native source ranges must reference user-authored locations",
            ));
        }
        let source_id = location
            .source_id
            .as_deref()
            .ok_or_else(|| DebuggerError::new("native source range is missing its SourceId"))?;
        let source = sources.get(source_id).ok_or_else(|| {
            DebuggerError::new(format!(
                "native source range references unknown SourceId {source_id:?}"
            ))
        })?;
        if location.start.is_none_or(|position| position.line == 0)
            || location.end.is_none_or(|position| position.line == 0)
            || location
                .start
                .zip(location.end)
                .is_none_or(|(start, end)| (start.line, start.column) >= (end.line, end.column))
            || location.source_path.as_deref() != Some(source.path.as_str())
            || location.source_sha256.as_ref() != source.sha256.as_ref()
            || !location.inline_chain.is_empty()
        {
            return Err(DebuggerError::new(
                "native source range does not match verified source metadata or claims unsupported inline frames",
            ));
        }
        if location
            .scope_id
            .as_deref()
            .is_some_and(|id| !valid_api_id(id))
            || location.binding_ids.iter().any(|id| !valid_api_id(id))
            || {
                let mut ids = HashSet::new();
                location.binding_ids.iter().any(|id| {
                    !ids.insert(id.as_str())
                        || !function.bindings.iter().any(|binding| binding.id == *id)
                })
            }
        {
            return Err(DebuggerError::new(
                "native source range contains an invalid scope or binding id",
            ));
        }
    }

    let mut safepoint_ids = HashSet::new();
    let mut safepoint_offsets = HashSet::new();
    let mut aggregate_live_slots = 0_usize;
    for point in &function.safepoints {
        aggregate_live_slots = aggregate_live_slots
            .checked_add(point.expected_live_slots.len())
            .ok_or_else(|| DebuggerError::new("native debugger live-slot count overflow"))?;
        if !safepoint_ids.insert(point.safepoint_id)
            || !safepoint_offsets.insert(point.native_offset)
            || point.expected_live_slots.len() > MAX_NATIVE_ROOT_SLOTS
            || aggregate_live_slots > MAX_NATIVE_ROOT_MAP_ENTRIES
            || point
                .expected_live_slots
                .iter()
                .any(|slot| *slot as usize >= MAX_NATIVE_ROOT_SLOTS)
            || point
                .expected_live_slots
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
        {
            return Err(DebuggerError::new(
                "native debugger safepoints must have unique IDs/offsets and canonical bounded OGM-65 live-slot maps",
            ));
        }
    }

    let mut binding_ids = HashSet::new();
    for binding in &function.bindings {
        if !valid_api_id(&binding.id)
            || binding.name.is_empty()
            || binding.name.chars().count() > 512
            || !binding_ids.insert(binding.id.as_str())
            || binding
                .root_slot
                .is_some_and(|slot| slot as usize >= MAX_NATIVE_ROOT_SLOTS)
        {
            return Err(DebuggerError::new("native binding metadata is invalid"));
        }
    }
    Ok(())
}

fn valid_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn same_source_file_identity(left: &SourceFile, right: &SourceFile) -> bool {
    left.path == right.path
        && left.language == right.language
        && matches!(
            (&left.sha256, &right.sha256),
            (Some(left_digest), Some(right_digest)) if left_digest == right_digest
        )
}

fn qualified_source_id(function_id: &str, local_id: &str) -> String {
    qualified_source_id_with_nonce(function_id, local_id, 0)
}

fn qualified_source_id_with_nonce(function_id: &str, local_id: &str, nonce: u32) -> String {
    let mut raw = format!(
        "fn_{}_{}_{}_{}",
        function_id.len(),
        function_id,
        local_id.len(),
        local_id
    );
    if nonce != 0 {
        raw.push_str(&format!("_{nonce}"));
    }
    if raw.len() <= 128 {
        return raw;
    }
    let hash = raw
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325_u64, |state, byte| {
            (state ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    let prefix = raw.chars().take(111).collect::<String>();
    format!("{prefix}_{hash:016x}")
}

fn unique_qualified_source_id(
    function_id: &str,
    local_id: &str,
    reserved: &HashSet<String>,
    assigned: &mut HashSet<String>,
) -> Result<String, DebuggerError> {
    let mut nonce = 0_u32;
    loop {
        let candidate = if nonce == 0 {
            qualified_source_id(function_id, local_id)
        } else {
            qualified_source_id_with_nonce(function_id, local_id, nonce)
        };
        if !reserved.contains(&candidate) && assigned.insert(candidate.clone()) {
            return Ok(candidate);
        }
        nonce = nonce
            .checked_add(1)
            .ok_or_else(|| DebuggerError::new("canonical SourceId space exhausted"))?;
    }
}

fn valid_api_id(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 || !value.is_ascii() {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | ':' | '-')
        })
}

fn parse_position(value: Option<&JsonValue>) -> Option<SourcePosition> {
    let value = value?;
    let line = u32::try_from(value.get("line")?.as_u64()?).ok()?;
    if line == 0 {
        return None;
    }
    Some(SourcePosition {
        line,
        column: u32::try_from(value.get("column")?.as_u64()?).ok()?,
    })
}

fn module_function_identity(image: &FunctionImage) -> Option<ModuleFunctionIdentity> {
    let metadata = image.artifact.manifest.get("metadata")?;
    let code_cache_id = metadata.pointer("/code_cache/id")?.as_str()?;
    let code_cache_version = metadata.pointer("/code_cache/version")?.as_str()?;
    let code_sha256 = image.artifact.manifest.get("code_sha256")?.as_str()?;
    if !valid_api_id(code_cache_id)
        || code_cache_version.is_empty()
        || code_cache_version.chars().count() > 128
        || code_sha256.len() != 64
        || !code_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(ModuleFunctionIdentity {
        code_generation: code_generation(image)?,
        code_cache_id: code_cache_id.to_owned(),
        code_cache_version: code_cache_version.to_owned(),
        code_sha256: code_sha256.to_owned(),
    })
}

fn code_generation(image: &FunctionImage) -> Option<CodeGeneration> {
    let metadata = image.artifact.manifest.get("metadata")?;
    let id = metadata.pointer("/code_generation/id")?.as_str()?;
    let version = metadata.pointer("/code_generation/version")?.as_str()?;
    if !valid_api_id(id) || version.is_empty() || version.chars().count() > 128 {
        return None;
    }
    Some(CodeGeneration {
        id: id.to_owned(),
        version: version.to_owned(),
    })
}

fn same_source_file_line(left: &SourceKey, right: &SourceKey) -> bool {
    left.source_id == right.source_id && left.line == right.line
}

fn same_source_line(left: &SourceKey, right: &SourceKey) -> bool {
    left.function_id == right.function_id
        && left.source_id == right.source_id
        && left.line == right.line
}

fn source_key(function_id: &str, location: &SourceLocation) -> Option<SourceKey> {
    if location.origin != "user" {
        return None;
    }
    let start = location.start?;
    Some(SourceKey {
        function_id: function_id.to_owned(),
        source_id: location.source_id.clone()?,
        line: start.line,
        column: start.column,
    })
}

fn unavailable_value() -> DebugValue {
    DebugValue {
        value_type: "unavailable".to_owned(),
        preview: "<unavailable>".to_owned(),
        object_id: None,
        availability: "unavailable".to_owned(),
        truncated: false,
    }
}

fn find_frame<'a>(
    callers: &'a [VmFrame],
    current: &'a VmFrame,
    current_location: Option<&'a InstructionLocation>,
    requested_id: &str,
) -> Option<(&'a VmFrame, Option<InstructionLocation>)> {
    if frame_id(current) == requested_id {
        return Some((current, current_location.cloned()));
    }
    for frame in callers.iter().rev() {
        if frame_id(frame) == requested_id {
            return Some((
                frame,
                frame
                    .last_offset
                    .and_then(|offset| frame.image.location(offset)),
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use ogma_compiler::compile_to_bytecode;
    use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
    use ogma_runtime::{
        HeapConfig, NativeFrameDescriptor, NativeSafepointMap, PropertyDescriptor, ValueType,
    };
    use oxc_allocator::Allocator;

    #[test]
    fn frame_and_inspection_roots_survive_gc_while_execution_is_paused() {
        let source_text = "function run(subject) {\n  return subject;\n}\n";
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm49-paused-gc",
            "memory:///ogm49-paused-gc.js",
            None,
            source_text,
        )
        .expect("debugger test source is valid");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("debugger test source parses");
        let compiled = compile_to_bytecode(&parsed).expect("debugger test source compiles");
        let entry_id = compiled
            .functions
            .iter()
            .find(|function| function.name == "run")
            .expect("run entry exists")
            .id
            .clone();
        let artifacts = compiled
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts)
            .expect("compiler-produced artifacts pass bytecode verification");

        let functions = module.functions();
        let source_id = functions
            .iter()
            .find_map(|function| {
                (0..4096_u32)
                    .filter_map(|offset| module.source_location(&function.id, offset))
                    .find_map(|location| {
                        let source = location.source?;
                        let start = source.get("start")?;
                        if start.get("line")?.as_u64()? != 2 {
                            return None;
                        }
                        Some(source.get("file")?.as_str()?.to_owned())
                    })
            })
            .expect("return statement has a source mapping");
        let (mut session, handle) = module
            .create_debugger_session()
            .expect("debugger indexes verified source metadata");
        let breakpoint = session
            .set_breakpoint(source_id, 2, None, None, None)
            .expect("return statement breakpoint is accepted");
        assert!(breakpoint.verified, "{breakpoint:?}");

        let handle_state = handle.clone();
        let controller = thread::spawn(move || {
            let event = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("event channel is connected")
                .expect("breakpoint stops the interpreter");
            assert!(
                matches!(event, DebuggerEvent::Stopped(StoppedEvent { reason, .. }) if reason == "breakpoint")
            );

            // The VM instruction root scope remains open during this owner-thread collection.
            handle
                .collect_garbage_for_test()
                .expect("live frame registers remain rooted during collection");

            let stack = handle
                .get_stack()
                .expect("VM frame survives paused collection");
            let scopes = handle
                .get_scopes(stack[0].id.clone())
                .expect("lexical environment survives paused collection");
            let subject = scopes
                .iter()
                .flat_map(|scope| &scope.variables)
                .find(|variable| variable.name == "subject")
                .expect("parameter is present in the current scope");
            assert_eq!(subject.value.value_type, "object");
            let object_id = subject
                .value
                .object_id
                .clone()
                .expect("object gets an opaque paused inspection handle");

            // A second collection validates the persistent host handle between
            // the variable and descriptor-inspection requests.
            handle
                .collect_garbage_for_test()
                .expect("inspection handle remains rooted during collection");
            let inspected = handle
                .inspect_object(object_id, 16)
                .expect("object remains inspectable after GC");
            assert!(
                inspected.properties.iter().any(|property| {
                    property.name == "answer" && property.value.preview == "42"
                })
            );

            handle
                .detach()
                .expect("detach releases all inspection handles");
            assert_eq!(
                handle.backend_capabilities().get("safeInspection"),
                Some(&false),
                "detach must immediately disable debugger inspection"
            );
        });

        let mut heap = Heap::new(HeapConfig::default()).expect("Runtime heap");
        let object = heap.allocate_object().expect("managed object");
        let roots = heap.open_scope().expect("object initialization root scope");
        heap.scope_root(roots, object)
            .expect("object is rooted while initialized");
        let property = heap
            .intern_property_key("answer")
            .expect("object property key");
        assert!(
            heap.define_own_property(
                object,
                property,
                PropertyDescriptor::data(Value::number(42.0), true, true, true),
            )
            .expect("object property descriptor is accepted")
        );
        heap.close_scope(roots).expect("initialization root closes");

        let report = module
            .execute_debugged(
                &mut heap,
                &entry_id,
                &[object],
                &mut super::super::NoHost,
                Default::default(),
                &mut session,
            )
            .expect("debugged execution completes after detach");
        controller.join().expect("GC debugger controller completes");
        assert!(
            matches!(report.completion, super::super::ExecutionCompletion::Return(value) if value.value_type() == ValueType::Object)
        );
        assert_eq!(
            handle_state.backend_capabilities().get("executionFinished"),
            Some(&true),
            "only natural execution completion sets the finished capability"
        );

        let roots = heap.root_snapshot();
        assert_eq!(roots.interpreter_frames, 0);
        assert_eq!(roots.temporary_scopes, 0);
        assert_eq!(roots.persistent_host_roots, 0);
    }

    #[test]
    fn detach_disables_debugger_without_marking_execution_finished() {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "debugger-detach",
            "memory:///debugger-detach.js",
            None,
            "function run() { return 1; }",
        )
        .expect("debugger detach test source is valid");
        let parsed =
            parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("compiled artifacts verify");
        let (mut session, handle) =
            DebuggerSession::new(&module).expect("debugger session is created");
        session.activate().expect("debugger session activates");

        let mut heap = Heap::new(HeapConfig::default()).expect("Runtime heap");
        session
            .detach(&mut heap)
            .expect("detaching releases debugger inspection state");

        let capabilities = handle.backend_capabilities();
        assert_eq!(capabilities.get("safeInspection"), Some(&false));
        assert_eq!(
            capabilities.get("executionFinished"),
            Some(&false),
            "detach is a debugger lifecycle transition, not an execution completion"
        );
    }

    #[test]
    fn native_debug_poll_stops_with_mixed_stack_and_gc_rooted_locals() {
        use ogma_runtime::{NativeFrameDescriptor, NativeSafepointMap};

        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm70-native-source",
            "memory:///ogm70-native-source.ts",
            None,
            "function run() { return 1; }",
        )
        .expect("native debugger source is valid");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("native debugger source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("native debugger source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module =
            ExecutableModule::load(artifacts).expect("native debugger test module verifies");
        let (mut session, handle) = module
            .create_debugger_session()
            .expect("debugger indexes interpreter source metadata");

        let generation = CodeGeneration {
            id: "native_codegen_ogm70".to_owned(),
            version: "1.0.0".to_owned(),
        };
        let source_digest = "a".repeat(64);
        let source_file = DebugSourceFile {
            source_id: "native_source_ogm70".to_owned(),
            path: "src/native.ts".to_owned(),
            language: "typescript".to_owned(),
            sha256: Some(source_digest.clone()),
        };
        let location = SourceLocation {
            origin: "user".to_owned(),
            source_id: Some(source_file.source_id.clone()),
            source_path: Some(source_file.path.clone()),
            source_language: Some(source_file.language.clone()),
            source_sha256: source_file.sha256.clone(),
            start: Some(SourcePosition {
                line: 11,
                column: 3,
            }),
            end: Some(SourcePosition {
                line: 11,
                column: 18,
            }),
            reason: None,
            scope_id: Some("scope_native_ogm70".to_owned()),
            binding_ids: vec!["binding_native_value".to_owned()],
            inline_chain: Vec::new(),
        };
        let function = NativeDebugFunction {
            function_id: 0x7001,
            function_name: "native_worker".to_owned(),
            code_generation: generation.clone(),
            backend: "cranelift".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            source_files: vec![source_file.clone()],
            source_ranges: vec![
                NativeDebugRange {
                    start_offset: 8,
                    end_offset: 32,
                    location,
                },
                NativeDebugRange {
                    start_offset: 32,
                    end_offset: 48,
                    location: SourceLocation {
                        origin: "user".to_owned(),
                        source_id: Some(source_file.source_id.clone()),
                        source_path: Some(source_file.path.clone()),
                        source_language: Some(source_file.language.clone()),
                        source_sha256: source_file.sha256.clone(),
                        start: Some(SourcePosition {
                            line: 12,
                            column: 3,
                        }),
                        end: Some(SourcePosition {
                            line: 12,
                            column: 18,
                        }),
                        reason: None,
                        scope_id: None,
                        binding_ids: Vec::new(),
                        inline_chain: Vec::new(),
                    },
                },
            ],
            safepoints: vec![
                NativeDebugSafepoint {
                    safepoint_id: 7,
                    native_offset: 16,
                    expected_live_slots: vec![0],
                },
                NativeDebugSafepoint {
                    safepoint_id: 8,
                    native_offset: 40,
                    expected_live_slots: Vec::new(),
                },
            ],
            bindings: vec![NativeDebugBinding {
                id: "binding_native_value".to_owned(),
                name: "nativeValue".to_owned(),
                mutable: false,
                root_slot: Some(0),
            }],
            separate_postmortem_symbols: true,
        };
        assert_eq!(native_source_range_index(&function.source_ranges, 7), None);
        assert_eq!(
            native_source_range_index(&function.source_ranges, 8),
            Some(0)
        );
        assert_eq!(
            native_source_range_index(&function.source_ranges, 31),
            Some(0)
        );
        assert_eq!(
            native_source_range_index(&function.source_ranges, 32),
            Some(1)
        );
        assert_eq!(
            native_source_range_index(&function.source_ranges, 47),
            Some(1)
        );
        assert_eq!(native_source_range_index(&function.source_ranges, 48), None);
        session
            .register_native_debug_function(function.clone())
            .expect("native source map and root-slot metadata are valid");
        assert_eq!(
            session
                .native_offset_for_safepoint(function.function_id, 7)
                .expect("registered safepoint has a final offset"),
            Some(16),
            "the stable OGM-65 safepoint ID resolves to the final linked code offset"
        );
        assert_eq!(
            session
                .native_offset_for_safepoint(function.function_id, 8)
                .expect("second registered safepoint has a final offset"),
            Some(40)
        );
        assert_eq!(
            session
                .native_offset_for_safepoint(0x7fff, 7)
                .expect("an unregistered function is not a debugger error"),
            None,
            "unknown native functions do not acquire guessed debugger offsets"
        );
        assert!(
            session
                .native_offset_for_safepoint(function.function_id, 99)
                .is_err(),
            "a registered function with an unmapped safepoint must fail closed"
        );
        let capabilities = handle.native_capabilities();
        assert_eq!(capabilities.len(), 1);
        assert!(capabilities[0].native_pause);
        assert!(capabilities[0].source_breakpoints);
        assert!(capabilities[0].source_stepping);
        assert!(capabilities[0].root_mapped_locals);
        assert!(!capabilities[0].lexical_scopes);
        assert!(!capabilities[0].inline_frames);
        assert!(!capabilities[0].unwind_and_exception_metadata);
        assert!(capabilities[0].separate_postmortem_symbols);

        let breakpoint = session
            .set_breakpoint(
                source_file.source_id.clone(),
                11,
                None,
                Some(source_digest.clone()),
                Some(generation.clone()),
            )
            .expect("native source breakpoint is accepted");
        assert!(breakpoint.verified, "{breakpoint:?}");

        let mut with_unpolled_range = function.clone();
        with_unpolled_range.function_id = 0x7006;
        with_unpolled_range.source_ranges.push(NativeDebugRange {
            start_offset: 64,
            end_offset: 96,
            location: SourceLocation {
                origin: "user".to_owned(),
                source_id: Some(source_file.source_id.clone()),
                source_path: Some(source_file.path.clone()),
                source_language: Some(source_file.language.clone()),
                source_sha256: source_file.sha256.clone(),
                start: Some(SourcePosition {
                    line: 24,
                    column: 3,
                }),
                end: Some(SourcePosition {
                    line: 24,
                    column: 18,
                }),
                reason: None,
                scope_id: None,
                binding_ids: Vec::new(),
                inline_chain: Vec::new(),
            },
        });
        session
            .register_native_debug_function(with_unpolled_range)
            .expect("unmapped portions of native code may remain without source-control polls");
        let unpolled_breakpoint = session
            .set_breakpoint(
                source_file.source_id.clone(),
                24,
                None,
                Some(source_digest.clone()),
                Some(generation.clone()),
            )
            .expect("native source breakpoint request is accepted");
        assert!(
            !unpolled_breakpoint.verified,
            "a source range without a matching debugger poll must not be advertised as an executable breakpoint"
        );

        // Aggregate capabilities are monotonic across functions for the same
        // backend/target pair, including external post-mortem symbol support.
        session
            .register_native_debug_function(NativeDebugFunction {
                function_id: 0x7007,
                function_name: "native_without_symbols".to_owned(),
                code_generation: generation.clone(),
                backend: "cranelift".to_owned(),
                target_triple: "x86_64-unknown-linux-gnu".to_owned(),
                source_files: Vec::new(),
                source_ranges: Vec::new(),
                safepoints: Vec::new(),
                bindings: Vec::new(),
                separate_postmortem_symbols: false,
            })
            .expect("additional function for an existing target");
        assert!(
            handle.native_capabilities()[0].separate_postmortem_symbols,
            "one function without a separate symbol file must not erase target capability"
        );

        let invalid = NativeDebugFunction {
            function_id: 0x7002,
            source_files: vec![DebugSourceFile {
                source_id: "source_traversal".to_owned(),
                path: "../outside.ts".to_owned(),
                language: "typescript".to_owned(),
                sha256: None,
            }],
            ..function.clone()
        };
        assert!(
            session.register_native_debug_function(invalid).is_err(),
            "untrusted native metadata cannot register parent-directory paths"
        );

        let mut unsupported_inline = function.clone();
        unsupported_inline.function_id = 0x7003;
        unsupported_inline.source_ranges[0]
            .location
            .inline_chain
            .push(InlineFrame {
                function: "inlined_worker".to_owned(),
                file: source_file.source_id.clone(),
                start: SourcePosition {
                    line: 11,
                    column: 3,
                },
                end: SourcePosition {
                    line: 11,
                    column: 18,
                },
            });
        assert!(
            session
                .register_native_debug_function(unsupported_inline)
                .is_err(),
            "optimized inline-frame metadata must fail closed until its frame ordering and scopes are supported"
        );

        let mut heap = Heap::new(HeapConfig::default()).expect("Runtime heap");
        let object = heap.allocate_object().expect("native rooted object");
        let descriptor = NativeFrameDescriptor {
            function_id: function.function_id,
            root_slot_count: 1,
            safepoints: vec![
                NativeSafepointMap {
                    id: 7,
                    live_slots: vec![0],
                },
                NativeSafepointMap {
                    id: 8,
                    live_slots: Vec::new(),
                },
            ],
        };
        let native_token = heap
            .enter_native_frame(descriptor, 7, &[(0, object)])
            .expect("native frame publishes the exact entry root map");

        let (caller_image, caller_offset, caller_location) = module
            .functions
            .values()
            .find_map(|image| {
                image.artifact.instructions.iter().find_map(|instruction| {
                    image
                        .location(instruction.offset)
                        .map(|location| (Rc::clone(image), instruction.offset, location))
                })
            })
            .expect("interpreter fixture contains a source-mapped instruction");
        let interpreter_function_id = caller_image.id.clone();
        let options = super::super::ExecutionOptions::default();
        let mut state = super::super::ExecutionState::new(&options).expect("execution state");
        let interpreter_frame = state
            .push_frame(super::super::ExecutionFrameSnapshot {
                kind: super::super::ExecutionFrameKind::Interpreter,
                function_id: interpreter_function_id,
                function_name: "run".to_owned(),
                closure_context: None,
                location: None,
            })
            .expect("interpreter activation");
        state
            .call_stack
            .last_mut()
            .expect("interpreter top frame")
            .interpreter_location = Some((Rc::clone(&caller_image), caller_offset));
        let callback_frame = state
            .push_host_callback_frame(
                "host:test".to_owned(),
                "native callback".to_owned(),
                Some(caller_location.clone()),
            )
            .expect("host callback activation");
        let mut native_context = super::super::HostCallContext {
            heap: &mut heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 1,
            this_value: Value::undefined(),
            module: Some(&module),
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: Some(caller_location),
            call_site_cache: std::cell::OnceCell::new(),
        };
        let native_execution_frame = native_context
            .push_native_execution_frame(function.function_id, native_token)
            .expect("native activation uses the shared execution journal");
        drop(native_context);

        session.activate().expect("debugger session starts");
        let controller = thread::spawn(move || {
            let event = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("native stop event channel")
                .expect("native source breakpoint stops execution");
            assert!(matches!(
                event,
                DebuggerEvent::Stopped(StoppedEvent { reason, frame_id, location: Some(_), .. })
                    if reason == "breakpoint" && frame_id.starts_with("native-frame-")
            ));
            handle
                .collect_garbage_for_test()
                .expect("native root stays live while debugger pauses at a GC safepoint");
            let stack = handle
                .get_stack()
                .expect("mixed activation stack is available");
            assert_eq!(stack.len(), 3);
            assert_eq!(stack[0].backend, "cranelift");
            assert_eq!(stack[1].backend, "host-callback");
            assert_eq!(stack[2].backend, "interpreter");
            assert_eq!(
                stack[1].location, stack[2].location,
                "the FFI transition frame retains the caller's verified source location"
            );
            assert_eq!(
                stack[0]
                    .location
                    .as_ref()
                    .and_then(|item| item.start)
                    .map(|item| item.line),
                Some(11),
                "the native source range wins over the interpreter call-site fallback"
            );
            let scopes = handle
                .get_scopes(stack[0].id.clone())
                .expect("native scopes use published root slots only");
            let native_value = scopes
                .iter()
                .flat_map(|scope| &scope.variables)
                .find(|item| item.name == "nativeValue")
                .expect("root-mapped native local is listed");
            assert_eq!(native_value.availability, "available");
            assert_eq!(native_value.value.value_type, "object");
            handle
                .resume()
                .expect("resume the first native source breakpoint");
            let loop_event = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("native loop breakpoint event channel")
                .expect("the same source breakpoint triggers again on native-PC loop re-entry");
            assert!(matches!(
                loop_event,
                DebuggerEvent::Stopped(StoppedEvent { reason, frame_id, location: Some(_), .. })
                    if reason == "breakpoint" && frame_id.starts_with("native-frame-")
            ));
            handle
                .step_over()
                .expect("native source step-over is accepted while paused");

            let event = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("native source step event channel")
                .expect("step-over stops at the next mapped source line");
            assert!(matches!(
                event,
                DebuggerEvent::Stopped(StoppedEvent {
                    reason,
                    frame_id,
                    location: Some(SourceLocation {
                        start: Some(SourcePosition { line: 12, .. }),
                        ..
                    }),
                    ..
                }) if reason == "step" && frame_id.starts_with("native-frame-")
            ));
            let stepped_stack = handle
                .get_stack()
                .expect("native stack remains available after source step-over");
            assert_eq!(
                stepped_stack[0]
                    .location
                    .as_ref()
                    .and_then(|item| item.start)
                    .map(|item| item.line),
                Some(12)
            );
            assert!(
                handle
                    .get_scopes(stepped_stack[0].id.clone())
                    .expect("unmapped native binding is not fabricated")
                    .is_empty(),
                "native scopes must remain empty when the current source range has no live binding metadata"
            );
            handle
                .detach()
                .expect("detach releases paused inspection handles");
        });

        session
            .before_native_instruction(
                &mut heap,
                &mut state,
                native_token,
                function.function_id,
                7,
                16,
            )
            .expect("first native breakpoint resumes after the controller continues");
        session
            .before_native_instruction(
                &mut heap,
                &mut state,
                native_token,
                function.function_id,
                7,
                16,
            )
            .expect("the same native source breakpoint fires again on loop re-entry");
        heap.publish_native_safepoint(native_token, 8, &[])
            .expect("native step publishes the exact empty OGM-65 live-root map");
        session
            .before_native_instruction(
                &mut heap,
                &mut state,
                native_token,
                function.function_id,
                8,
                40,
            )
            .expect("native step-over returns after detach");

        controller
            .join()
            .expect("native debugger controller completes");
        session
            .finish(&mut heap)
            .expect("debugger finish releases inspection roots");
        state
            .pop_frame(native_execution_frame)
            .expect("native frame leaves LIFO");
        heap.leave_native_frame(native_token)
            .expect("native GC root frame leaves");
        state
            .pop_frame(callback_frame)
            .expect("callback frame leaves LIFO");
        state
            .pop_frame(interpreter_frame)
            .expect("interpreter frame leaves LIFO");
        assert!(heap.root_snapshot().native_frames == 0);
        assert!(heap.root_snapshot().persistent_host_roots == 0);
    }

    #[test]
    fn native_debugger_safe_point_overhead_is_measured_with_and_without_session() {
        use std::hint::black_box;
        use std::time::Instant;

        use ogma_runtime::{NativeFrameDescriptor, NativeSafepointMap};

        const FUNCTION_ID: u64 = 0x7004;
        const ITERATIONS: usize = 5_000;
        const SAMPLES: usize = 9;

        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm70-native-overhead",
            "memory:///ogm70-native-overhead.ts",
            None,
            "function run() { return 1; }",
        )
        .expect("overhead fixture source");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("overhead fixture parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("overhead fixture compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("overhead module verifies");
        let (mut session, _handle) = module
            .create_debugger_session()
            .expect("debugger session for overhead measurement");
        let digest = "d".repeat(64);
        let source_file = DebugSourceFile {
            source_id: "source_native_overhead".to_owned(),
            path: "src/native-overhead.ts".to_owned(),
            language: "typescript".to_owned(),
            sha256: Some(digest.clone()),
        };
        session
            .register_native_debug_function(NativeDebugFunction {
                function_id: FUNCTION_ID,
                function_name: "native_overhead".to_owned(),
                code_generation: CodeGeneration {
                    id: "native_overhead_codegen".to_owned(),
                    version: "1".to_owned(),
                },
                backend: "benchmark-hook".to_owned(),
                target_triple: "test-host".to_owned(),
                source_files: vec![source_file.clone()],
                source_ranges: vec![NativeDebugRange {
                    start_offset: 0,
                    end_offset: 32,
                    location: SourceLocation {
                        origin: "user".to_owned(),
                        source_id: Some(source_file.source_id.clone()),
                        source_path: Some(source_file.path.clone()),
                        source_language: Some(source_file.language.clone()),
                        source_sha256: Some(digest),
                        start: Some(SourcePosition { line: 1, column: 1 }),
                        end: Some(SourcePosition {
                            line: 1,
                            column: 20,
                        }),
                        reason: None,
                        scope_id: None,
                        binding_ids: Vec::new(),
                        inline_chain: Vec::new(),
                    },
                }],
                safepoints: vec![NativeDebugSafepoint {
                    safepoint_id: 7,
                    native_offset: 16,
                    expected_live_slots: vec![0],
                }],
                bindings: Vec::new(),
                separate_postmortem_symbols: false,
            })
            .expect("register native debugger benchmark metadata");

        let mut heap = Heap::new(HeapConfig::default()).expect("Runtime heap");
        let live_root = heap.allocate_object().expect("native GC root value");
        let roots = [(0, live_root)];
        let native_token = heap
            .enter_native_frame(
                NativeFrameDescriptor {
                    function_id: FUNCTION_ID,
                    root_slot_count: 1,
                    safepoints: vec![NativeSafepointMap {
                        id: 7,
                        live_slots: vec![0],
                    }],
                },
                7,
                &roots,
            )
            .expect("enter native benchmark frame with one live GC root");
        let mut state =
            super::super::ExecutionState::new(&super::super::ExecutionOptions::default())
                .expect("execution state");
        let execution_frame = state
            .push_frame(super::super::ExecutionFrameSnapshot {
                kind: super::super::ExecutionFrameKind::Native,
                function_id: format!("native:{FUNCTION_ID}"),
                function_name: "native_overhead".to_owned(),
                closure_context: None,
                location: None,
            })
            .expect("native execution frame");
        state
            .call_stack
            .last_mut()
            .expect("native frame top")
            .native_frame_token = Some(native_token);

        let run_sample = |with_debugger: bool,
                          session: &mut DebuggerSession,
                          heap: &mut Heap,
                          state: &mut super::super::ExecutionState| {
            let start = Instant::now();
            for iteration in 0..ITERATIONS {
                heap.publish_native_safepoint(native_token, 7, &roots)
                    .expect("publish exact live root map");
                let completed_work_units = black_box((iteration & 1) as u64);
                state
                    .poll_native_execution(completed_work_units, false, 1)
                    .expect("shared budget-only poll");
                let native_offset = black_box(16_u32);
                if with_debugger {
                    session
                        .before_native_instruction(
                            heap,
                            state,
                            native_token,
                            FUNCTION_ID,
                            7,
                            native_offset,
                        )
                        .expect("non-blocking debugger safe point");
                } else {
                    state
                        .call_stack
                        .last_mut()
                        .expect("native frame active")
                        .native_offset = Some(native_offset);
                }
            }
            black_box(state.instructions_executed);
            start.elapsed().as_nanos() / ITERATIONS as u128
        };

        // Warm both code paths before collecting per-poll medians.
        for _ in 0..3 {
            black_box(run_sample(false, &mut session, &mut heap, &mut state));
        }
        session
            .activate()
            .expect("activate debugger for measured path");
        for _ in 0..3 {
            black_box(run_sample(true, &mut session, &mut heap, &mut state));
        }
        let mut disabled = Vec::with_capacity(SAMPLES);
        let mut enabled = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            disabled.push(run_sample(false, &mut session, &mut heap, &mut state));
            enabled.push(run_sample(true, &mut session, &mut heap, &mut state));
        }
        disabled.sort_unstable();
        enabled.sort_unstable();
        let disabled_median = disabled[SAMPLES / 2];
        let enabled_median = enabled[SAMPLES / 2];
        let delta = enabled_median.saturating_sub(disabled_median);
        eprintln!(
            "OGM-70 safe-point hook overhead (live root + charged work): disabled={} ns/poll, enabled={} ns/poll, delta={} ns/poll, ratio={:.2}x; {} samples x {} polls",
            disabled_median,
            enabled_median,
            delta,
            enabled_median as f64 / disabled_median.max(1) as f64,
            SAMPLES,
            ITERATIONS
        );
        assert!(disabled_median > 0);
        assert!(enabled_median >= disabled_median);

        session
            .finish(&mut heap)
            .expect("finish debugger measurement");
        state
            .pop_frame(execution_frame)
            .expect("pop native execution frame");
        heap.leave_native_frame(native_token)
            .expect("leave native GC frame");
        assert_eq!(heap.root_snapshot().native_frames, 0);
    }

    #[test]
    fn native_debug_metadata_allows_pause_only_without_resolved_source_offsets() {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm70-native-capabilities",
            "memory:///ogm70-native-capabilities.js",
            None,
            "function run() { return 1; }",
        )
        .expect("test source is valid");
        let parsed =
            parse(&allocator, &source, ParseRequestOptions::default()).expect("test source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("test source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("artifacts verify");
        let (mut session, handle) = module.create_debugger_session().expect("debugger session");
        let function = NativeDebugFunction {
            function_id: 0x7003,
            function_name: "native_without_polls".to_owned(),
            code_generation: CodeGeneration {
                id: "native_codegen".to_owned(),
                version: "1".to_owned(),
            },
            backend: "llvm".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            source_files: vec![DebugSourceFile {
                source_id: "source_native_no_polls".to_owned(),
                path: "src/no-polls.ts".to_owned(),
                language: "typescript".to_owned(),
                sha256: Some("c".repeat(64)),
            }],
            source_ranges: vec![NativeDebugRange {
                start_offset: 0,
                end_offset: 32,
                location: SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some("source_native_no_polls".to_owned()),
                    source_path: Some("src/no-polls.ts".to_owned()),
                    source_language: Some("typescript".to_owned()),
                    source_sha256: Some("c".repeat(64)),
                    start: Some(SourcePosition { line: 1, column: 1 }),
                    end: Some(SourcePosition {
                        line: 1,
                        column: 20,
                    }),
                    reason: None,
                    scope_id: None,
                    binding_ids: Vec::new(),
                    inline_chain: Vec::new(),
                },
            }],
            safepoints: vec![NativeDebugSafepoint {
                safepoint_id: 1,
                native_offset: 64,
                expected_live_slots: Vec::new(),
            }],
            bindings: Vec::new(),
            separate_postmortem_symbols: false,
        };
        session
            .register_native_debug_function(function.clone())
            .expect("metadata without debugger polls remains loadable");
        let capability = handle
            .native_capabilities()
            .into_iter()
            .next()
            .expect("target capability");
        assert!(capability.native_pause);
        assert!(!capability.source_breakpoints);
        assert!(!capability.source_stepping);
        assert!(!capability.root_mapped_locals);
        assert!(
            !capability.source_stepping,
            "one mapped source line permits breakpoints but does not prove source-to-source stepping"
        );
        assert_eq!(
            handle.backend_capabilities().get("nativeSourceBreakpoints"),
            Some(&false)
        );

        // An OGM-65 safepoint may pause native execution even when the backend
        // cannot resolve a source range for that machine offset. In that case
        // the debugger must retain the original interpreter call-site location
        // on both the FFI transition and native frame, never invent a native PC.
        let (caller_image, caller_offset, caller_location) = module
            .functions
            .values()
            .find_map(|image| {
                image.artifact.instructions.iter().find_map(|instruction| {
                    image
                        .location(instruction.offset)
                        .map(|location| (Rc::clone(image), instruction.offset, location))
                })
            })
            .expect("portable interpreter fixture contains a source-mapped instruction");
        let caller_function_id = caller_image.id.clone();
        let options = super::super::ExecutionOptions::default();
        let mut heap = Heap::new(HeapConfig::default()).expect("pause-only Runtime heap");
        let mut state =
            super::super::ExecutionState::new(&options).expect("pause-only execution state");
        let interpreter_frame = state
            .push_frame(super::super::ExecutionFrameSnapshot {
                kind: super::super::ExecutionFrameKind::Interpreter,
                function_id: caller_function_id,
                function_name: caller_image.name.clone(),
                closure_context: None,
                location: None,
            })
            .expect("interpreter caller frame");
        state
            .call_stack
            .last_mut()
            .expect("interpreter caller is active")
            .interpreter_location = Some((Rc::clone(&caller_image), caller_offset));
        let callback_frame = state
            .push_host_callback_frame(
                "host:pause-only".to_owned(),
                "pause-only FFI callback".to_owned(),
                Some(caller_location.clone()),
            )
            .expect("FFI transition frame");

        let native_token = heap
            .enter_native_frame(
                NativeFrameDescriptor {
                    function_id: function.function_id,
                    root_slot_count: 0,
                    safepoints: vec![NativeSafepointMap {
                        id: 1,
                        live_slots: Vec::new(),
                    }],
                },
                1,
                &[],
            )
            .expect("pause-only native root frame");
        let mut native_context = super::super::HostCallContext {
            heap: &mut heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 1,
            this_value: Value::undefined(),
            module: Some(&module),
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: Some(caller_location.clone()),
            call_site_cache: std::cell::OnceCell::new(),
        };
        let native_execution_frame = native_context
            .push_native_execution_frame(function.function_id, native_token)
            .expect("native frame is linked to the nearest interpreter caller");
        drop(native_context);

        session
            .request_pause()
            .expect("pause can be requested before native execution starts");
        session
            .activate()
            .expect("pause-only debugger session starts");
        let controller = std::thread::spawn(move || {
            let event = handle
                .recv_event_timeout(std::time::Duration::from_secs(5))
                .expect("pause-only native event channel")
                .expect("unmapped native safepoint still pauses execution");
            assert!(matches!(
                event,
                DebuggerEvent::Stopped(StoppedEvent { reason, frame_id, location: None, .. })
                    if reason == "pause" && frame_id.starts_with("native-frame-")
            ));
            let stack = handle
                .get_stack()
                .expect("pause-only native execution keeps the shared stack inspectable");
            assert_eq!(stack.len(), 3);
            assert_eq!(stack[0].backend, "llvm");
            assert_eq!(stack[1].backend, "host-callback");
            assert_eq!(stack[2].backend, "interpreter");
            assert_eq!(stack[0].location, stack[2].location);
            assert_eq!(stack[1].location, stack[2].location);
            assert!(
                stack[0].scope_ids.is_empty(),
                "a caller call-site fallback must not advertise interpreter bindings as native locals"
            );
            assert_eq!(
                stack[0].location.as_ref(),
                stack[2].location.as_ref(),
                "native and FFI frames fall back to the verified interpreter call site"
            );
            assert!(
                handle
                    .get_scopes(stack[0].id.clone())
                    .expect("unmapped native frame has no fabricated locals")
                    .is_empty()
            );
            handle.resume().expect("resume pause-only native execution");
        });

        session
            .before_native_instruction(
                &mut heap,
                &mut state,
                native_token,
                function.function_id,
                1,
                64,
            )
            .expect("unmapped native safepoint resumes cleanly");
        controller.join().expect("pause-only controller joins");
        session
            .finish(&mut heap)
            .expect("pause-only debugger session finishes");
        state
            .validate_top_frame(native_execution_frame)
            .expect("native frame remains top through pause");
        heap.leave_native_frame(native_token)
            .expect("native shadow-root frame leaves after pause");
        state
            .pop_frame(native_execution_frame)
            .expect("native execution frame leaves after root frame");
        state
            .pop_frame(callback_frame)
            .expect("FFI transition frame leaves");
        state
            .pop_frame(interpreter_frame)
            .expect("interpreter caller leaves");
        assert_eq!(heap.root_snapshot().native_frames, 0);
    }

    #[test]
    fn native_debug_poll_rejects_metadata_that_disagrees_with_the_active_ogm65_live_slots() {
        const FUNCTION_ID: u64 = 0x7010;
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm70-native-live-map",
            "memory:///ogm70-native-live-map.js",
            None,
            "function run() { return 1; }",
        )
        .expect("native live-map source");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("native live-map source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("native live-map caller compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("native live-map module verifies");
        let (mut session, handle) = module.create_debugger_session().expect("debugger session");
        let source_file = DebugSourceFile {
            source_id: "source_native_live_map".to_owned(),
            path: "src/native-live-map.ts".to_owned(),
            language: "typescript".to_owned(),
            sha256: Some("d".repeat(64)),
        };
        let function = NativeDebugFunction {
            function_id: FUNCTION_ID,
            function_name: "native_live_map".to_owned(),
            code_generation: CodeGeneration {
                id: "native_live_map_codegen".to_owned(),
                version: "1".to_owned(),
            },
            backend: "cranelift".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            source_files: vec![source_file.clone()],
            source_ranges: vec![NativeDebugRange {
                start_offset: 8,
                end_offset: 32,
                location: SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some(source_file.source_id.clone()),
                    source_path: Some(source_file.path.clone()),
                    source_language: Some(source_file.language.clone()),
                    source_sha256: source_file.sha256.clone(),
                    start: Some(SourcePosition { line: 7, column: 2 }),
                    end: Some(SourcePosition {
                        line: 7,
                        column: 18,
                    }),
                    reason: None,
                    scope_id: Some("scope_native_live_map".to_owned()),
                    binding_ids: vec!["binding_native_live_map_value".to_owned()],
                    inline_chain: Vec::new(),
                },
            }],
            safepoints: vec![NativeDebugSafepoint {
                safepoint_id: 1,
                native_offset: 16,
                // Intentionally disagrees with the active OGM-65 descriptor
                // below: the metadata omits the slot that is actually live.
                expected_live_slots: Vec::new(),
            }],
            bindings: vec![NativeDebugBinding {
                id: "binding_native_live_map_value".to_owned(),
                name: "nativeValue".to_owned(),
                mutable: false,
                root_slot: Some(0),
            }],
            separate_postmortem_symbols: false,
        };
        session
            .register_native_debug_function(function.clone())
            .expect("structurally valid metadata is registered");
        assert!(
            !handle.native_capabilities()[0].root_mapped_locals,
            "a binding slot reserved by metadata is not inspectable unless a matching safe point marks it live"
        );

        let mut malformed = function.clone();
        malformed.function_id += 1;
        malformed.safepoints[0].expected_live_slots = vec![0, 0];
        assert!(
            session.register_native_debug_function(malformed).is_err(),
            "duplicate expected OGM-65 root slots must be rejected at registration"
        );

        let mut oversized_maps = function.clone();
        oversized_maps.function_id += 2;
        let maximum_map = (0..MAX_NATIVE_ROOT_SLOTS as u32).collect::<Vec<_>>();
        oversized_maps.safepoints = (0..257_u32)
            .map(|index| NativeDebugSafepoint {
                safepoint_id: index,
                native_offset: 1_000 + index,
                expected_live_slots: maximum_map.clone(),
            })
            .collect();
        assert!(
            session
                .register_native_debug_function(oversized_maps)
                .is_err(),
            "the aggregate copied live-slot metadata must not exceed OGM-65's bounded root-map entry limit"
        );

        let mut oversized_safepoints = function.clone();
        oversized_safepoints.function_id += 3;
        oversized_safepoints.source_ranges.clear();
        oversized_safepoints.bindings.clear();
        oversized_safepoints.safepoints = (0..=MAX_NATIVE_SAFEPOINTS as u32)
            .map(|index| NativeDebugSafepoint {
                safepoint_id: index,
                native_offset: 10_000 + index,
                expected_live_slots: Vec::new(),
            })
            .collect();
        assert!(
            session
                .register_native_debug_function(oversized_safepoints)
                .is_err(),
            "debug metadata must use the same safepoint limit as OGM-65 native frame descriptors"
        );

        let mut heap = Heap::new(HeapConfig::default()).expect("Runtime heap");
        let live_value = heap.allocate_object().expect("native root value");
        let native_token = heap
            .enter_native_frame(
                NativeFrameDescriptor {
                    function_id: FUNCTION_ID,
                    root_slot_count: 1,
                    safepoints: vec![NativeSafepointMap {
                        id: 1,
                        live_slots: vec![0],
                    }],
                },
                1,
                &[(0, live_value)],
            )
            .expect("active OGM-65 frame publishes the actual live root");
        let options = super::super::ExecutionOptions::default();
        let mut state = super::super::ExecutionState::new(&options).expect("execution state");
        let mut context = super::super::HostCallContext {
            heap: &mut heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 1,
            this_value: Value::undefined(),
            module: Some(&module),
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: None,
            call_site_cache: std::cell::OnceCell::new(),
        };
        let execution_frame = context
            .push_native_execution_frame(FUNCTION_ID, native_token)
            .expect("native execution frame matches the OGM-65 function identity");
        drop(context);

        session.activate().expect("debugger session starts");
        let error = session
            .before_native_instruction(&mut heap, &mut state, native_token, FUNCTION_ID, 1, 16)
            .expect_err(
                "debugger must reject source metadata before trusting a mismatched OGM-65 root map",
            );
        assert!(
            error.to_string().contains("live-slot set differs"),
            "wrong rejection reason: {error}"
        );
        assert_eq!(
            state
                .call_stack
                .last()
                .expect("native execution frame remains active")
                .native_offset,
            None,
            "a mismatched map must be rejected before the source offset is published to the mixed stack"
        );
        assert!(
            matches!(
                heap.native_frame_root(native_token, 0),
                Ok(value) if value.value_type() == ValueType::Object
            ),
            "the rejected poll must leave the original OGM-65 root published"
        );

        session
            .finish(&mut heap)
            .expect("failed debugger poll still allows normal debugger teardown");
        state
            .validate_top_frame(execution_frame)
            .expect("native frame remains top after rejected metadata");
        heap.leave_native_frame(native_token)
            .expect("release the exact OGM-65 shadow roots");
        state
            .pop_frame(execution_frame)
            .expect("pop the matching native execution frame");
        assert_eq!(heap.root_snapshot().native_frames, 0);
    }

    #[test]
    fn llvm_native_pause_without_resolved_dwarf_offsets_disables_source_control() {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm70-llvm-unresolved",
            "memory:///ogm70-llvm-unresolved.ts",
            None,
            "function run() { return 1; }",
        )
        .expect("LLVM source identity");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("LLVM test source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("LLVM test source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("LLVM test module verifies");
        let (mut session, handle) = module.create_debugger_session().expect("debugger session");
        session
            .register_native_debug_function(NativeDebugFunction {
                function_id: 0x7005,
                function_name: "llvm_without_resolved_offsets".to_owned(),
                code_generation: CodeGeneration {
                    id: "llvm_candidate_codegen".to_owned(),
                    version: "1".to_owned(),
                },
                backend: "llvm".to_owned(),
                target_triple: "x86_64-unknown-linux-gnu".to_owned(),
                source_files: vec![DebugSourceFile {
                    source_id: "llvm_source".to_owned(),
                    path: "src/llvm.ts".to_owned(),
                    language: "typescript".to_owned(),
                    sha256: Some("e".repeat(64)),
                }],
                source_ranges: Vec::new(),
                safepoints: vec![NativeDebugSafepoint {
                    safepoint_id: 3,
                    native_offset: 0,
                    expected_live_slots: Vec::new(),
                }],
                bindings: Vec::new(),
                separate_postmortem_symbols: true,
            })
            .expect("unresolved DWARF line tables remain loadable for native pause");
        let capability = handle
            .native_capabilities()
            .into_iter()
            .next()
            .expect("LLVM target capability");
        assert!(capability.native_pause);
        assert!(!capability.source_breakpoints);
        assert!(!capability.source_stepping);
        assert!(!capability.root_mapped_locals);
        assert!(capability.separate_postmortem_symbols);
        let reported = handle.backend_capabilities();
        assert_eq!(reported.get("nativePause"), Some(&true));
        assert_eq!(reported.get("nativeSourceBreakpoints"), Some(&false));
        assert_eq!(reported.get("nativeSourceStepping"), Some(&false));
    }

    #[test]
    fn debugger_string_previews_are_bounded_without_splitting_surrogate_pairs() {
        let input = "A😀B".encode_utf16().collect::<Vec<_>>();
        let (preview, truncated) = bounded_utf16_preview(&input, 2);
        assert_eq!(preview, "A😀");
        assert!(truncated);

        let (complete, truncated) = bounded_utf16_preview(&input, 3);
        assert_eq!(complete, "A😀B");
        assert!(!truncated);

        let long = vec![u16::from(b'x'); 1_000_000];
        let (preview, truncated) = bounded_utf16_preview(&long, MAX_PREVIEW_CHARS);
        assert_eq!(preview.chars().count(), MAX_PREVIEW_CHARS);
        assert!(truncated);
    }

    #[test]
    fn source_level_stepping_ignores_column_only_changes() {
        let first = SourceKey {
            function_id: "fn_run".to_owned(),
            source_id: "source_main".to_owned(),
            line: 12,
            column: 3,
        };
        let same_statement = SourceKey {
            column: 21,
            ..first.clone()
        };
        let next_statement = SourceKey {
            line: 13,
            ..first.clone()
        };
        let nested_function = SourceKey {
            function_id: "fn_inner".to_owned(),
            ..first.clone()
        };
        assert!(same_source_line(&first, &same_statement));
        assert!(same_source_file_line(&first, &nested_function));
        assert!(!same_source_file_line(&first, &next_statement));
        assert!(!same_source_line(&first, &next_statement));
        assert!(!same_source_line(&first, &nested_function));
    }

    #[test]
    fn source_identity_does_not_conflate_different_paths_with_identical_contents() {
        let source = |path: &str| super::SourceFile {
            path: path.to_owned(),
            language: "typescript".to_owned(),
            sha256: Some("a".repeat(64)),
            canonical_id: "shared_source".to_owned(),
        };
        let first = source("src/first.ts");
        let same_file = source("src/first.ts");
        let copied_file = source("src/copied.ts");

        assert!(same_source_file_identity(&first, &same_file));
        assert!(
            !same_source_file_identity(&first, &copied_file),
            "path is part of source identity even when language and content digest match"
        );

        let unknown_digest = super::SourceFile {
            sha256: None,
            ..same_file.clone()
        };
        assert!(
            !same_source_file_identity(&first, &unknown_digest),
            "missing content identity must not be treated as proof of equivalence"
        );
    }

    #[test]
    fn debugger_api_identifiers_follow_the_v1_schema() {
        assert!(valid_api_id("source_file"));
        assert!(valid_api_id("_module:entry-1.0"));
        assert!(valid_api_id(&format!("a{}", "b".repeat(127))));
        assert!(!valid_api_id(""));
        assert!(!valid_api_id("1starts_with_digit"));
        assert!(!valid_api_id("contains space"));
        assert!(!valid_api_id("contains/slash"));
        assert!(!valid_api_id("a".repeat(129).as_str()));
        assert!(!valid_api_id("éclair"));
        let canonical_a = qualified_source_id("a_b", "c");
        let canonical_b = qualified_source_id("a", "b_c");
        assert_ne!(canonical_a, canonical_b);
        assert!(valid_api_id(&canonical_a));
        let long_canonical = qualified_source_id(&"f".repeat(128), &"s".repeat(128));
        assert!(long_canonical.len() <= 128);
        assert!(valid_api_id(&long_canonical));
    }

    #[test]
    fn debugger_session_validates_artifact_identity_and_releases_finished_frame_state() {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm49-generation-identity",
            "memory:///ogm49-generation-identity.js",
            None,
            "function run() { return 1; }",
        )
        .expect("debugger test source is valid");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("debugger test source parses");
        let compiled = compile_to_bytecode(&parsed).expect("debugger test source compiles");
        let artifacts = compiled
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("compiler-produced artifacts verify");
        let (mut session, _handle) =
            DebuggerSession::new(&module).expect("debugger session indexes its module");
        session
            .validate_module(&module)
            .expect("session accepts the exact module it indexed");

        let function_id = session
            .module_generations
            .keys()
            .next()
            .expect("module includes a function")
            .clone();
        let mut changed = session
            .module_generations
            .get(&function_id)
            .expect("function has a code generation and cache identity")
            .clone();
        changed.code_generation.id = "different_generation".to_owned();
        session
            .module_generations
            .insert(function_id.clone(), changed.clone());
        assert!(session.validate_module(&module).is_err());

        let mut changed_cache = session
            .module_generations
            .get(&function_id)
            .expect("function has an indexed identity")
            .clone();
        changed_cache.code_cache_id = "different_cache".to_owned();
        session
            .module_generations
            .insert(function_id, changed_cache);
        assert!(session.validate_module(&module).is_err());

        let completed_frame_id = 42;
        session
            .last_instruction
            .insert(completed_frame_id, (7, None));
        session.frame_exited(completed_frame_id);
        assert!(
            !session.last_instruction.contains_key(&completed_frame_id),
            "completed VM frames release debugger source-step tracking"
        );
    }

    #[test]
    fn debugger_releases_instruction_tracking_for_every_vm_frame_unwound_by_throw() {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "debugger-unwind-tracking",
            "memory:///debugger-unwind-tracking.js",
            None,
            "function run() { function inner() { throw 42; } return inner(); }",
        )
        .expect("debugger unwind source is valid");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("debugger unwind source parses");
        let artifacts = compile_to_bytecode(&parsed)
            .expect("debugger unwind source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let module = ExecutableModule::load(artifacts).expect("debugger unwind module verifies");
        let entry = module
            .functions()
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run entry exists")
            .id;
        let (mut session, handle) = module
            .create_debugger_session()
            .expect("debugger session indexes the module");
        session.activate().expect("debugger session activates");

        let controller = thread::spawn(move || {
            let event = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("exception event channel")
                .expect("nested throw produces an exception event");
            assert!(
                matches!(event, DebuggerEvent::Exception(_)),
                "unexpected debugger event: {event:?}"
            );
            handle.resume().expect("resume the exception pause");
        });

        let options = super::super::ExecutionOptions::default();
        let mut state =
            super::super::ExecutionState::new(&options).expect("default execution state is valid");
        let mut heap = Heap::new(ogma_runtime::HeapConfig::default()).expect("Runtime heap");
        let completion = module
            .execute_with_state(
                &mut heap,
                &entry,
                &[],
                &mut super::super::NoHost,
                &options,
                &mut state,
                1,
                Some(&mut session),
            )
            .expect("debugged execution returns a JavaScript Throw completion");
        controller.join().expect("exception controller completes");
        assert!(matches!(
            completion,
            super::super::ExecutionCompletion::Throw(value) if value.as_number() == Some(42.0)
        ));
        assert!(
            state.call_stack.is_empty(),
            "all active frames were unwound"
        );
        assert!(
            session.last_instruction.is_empty(),
            "normal return and exceptional frame unwind both release per-frame debugger tracking"
        );
        session
            .finish(&mut heap)
            .expect("debugger cleanup completes after the unwind regression");
    }
}
