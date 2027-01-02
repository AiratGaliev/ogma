//! M1 register-bytecode execution engine.
//!
//! The interpreter consumes verifier-produced decoded instructions and the
//! shared Runtime. It deliberately has no parser, compiler or Core IR dependency.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

static NEXT_RUNTIME_FUNCTION_ID: AtomicU64 = AtomicU64::new(1);
static NATIVE_DISPATCH_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();

fn native_dispatch_trace_enabled() -> bool {
    *NATIVE_DISPATCH_TRACE_ENABLED
        .get_or_init(|| std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH_DETAILS").is_some())
}

/// Returns the stable non-zero FNV-1a identity for a static host capability name.
///
/// Registries reject collisions so generated native objects can resolve a
/// capability without embedding a process pointer or a second runtime table.
#[must_use]
pub fn stable_host_capability_identity(name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if hash == 0 { 1 } else { hash }
}

#[cfg(any(debug_assertions, feature = "debugger"))]
static NEXT_VM_FRAME_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(any(debug_assertions, feature = "debugger"))]
mod debugger;
#[cfg(any(debug_assertions, feature = "debugger"))]
pub use debugger::{
    Breakpoint, CodeGeneration, DebugSourceFile, DebugValue, DebuggerError, DebuggerEvent,
    DebuggerHandle, DebuggerPort, DebuggerSession, ExceptionEvent, InlineFrame, InspectedObject,
    InspectedProperty, NativeDebugBinding, NativeDebugFunction, NativeDebugRange,
    NativeDebugSafepoint, NativeDebugTargetCapabilities, ScopeSnapshot, SourceLocation,
    SourcePosition, StackFrameSnapshot, StoppedEvent, VariableSnapshot,
};

#[cfg(not(any(debug_assertions, feature = "debugger")))]
pub(crate) struct DebuggerSession;

use ogma_bytecode::{
    ArtifactJsonValue as JsonValue, BinaryOperation, CallKind, ConstantKind,
    DecodedRegisterInstruction, Diagnostic, RegisterOperation, UnaryOperation, VerifiedArtifact,
    verify_register_artifact_from_manifest,
};
use ogma_runtime::{
    BindingDefinition, BindingId, CallActivation, CaptureDefinition, CaptureMode, CollectionReport,
    ExternalMemoryCharge, FunctionDefinition, FunctionId, FunctionKind, Heap, HeapError,
    HostFunctionToken, HostHandle, LexicalEnvironment, NativeFrameDescriptor, NativeFrameToken,
    PromiseReaction, PropertyDescriptor, ScopeToken, Value, ValueType,
};

/// Cancellation signal shared with a host control thread.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Creates a non-cancelled signal.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cooperative cancellation.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// A cooperative VM interruption.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionInterruption {
    /// The instruction/fuel budget was exhausted.
    FuelExhausted,
    /// The host cancellation signal was set.
    Cancelled,
    /// The monotonic deadline or time budget elapsed.
    DeadlineExceeded,
}

/// A generated native/runtime-helper poll violated the configured maximum work window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionPollError {
    /// The caller reported more completed work than may occur between polls.
    WorkWindowExceeded {
        /// Maximum work units allowed by `ExecutionOptions::interrupt_poll_interval`.
        maximum: u64,
        /// Completed work units reported by the poll.
        requested: u64,
    },
}

/// Backwards-compatible name for callers that specifically account native work.
pub type NativeExecutionPollError = ExecutionPollError;

/// Observable completion of a synchronous M1 invocation.
///
/// Values in Return and Throw are transient Runtime values. After execute()
/// returns, the caller must promote a managed value with
/// Heap::retain_host_value before performing any operation that may collect.
#[derive(Clone, Copy, Debug)]
pub enum ExecutionCompletion {
    /// A normal JavaScript return value.
    Return(Value),
    /// A propagated JavaScript thrown value.
    Throw(Value),
    /// Cooperative interruption at a VM poll point.
    Interrupted(ExecutionInterruption),
}

/// Host execution limits and cooperative interrupt policy.
#[derive(Clone, Debug)]
pub struct ExecutionOptions {
    /// Maximum shared VM instructions and compiler-accounted native work units
    /// consumed across the complete call tree.
    pub instruction_budget: u64,
    /// Host call-depth ceiling, further restricted by the artifact manifest.
    pub max_call_depth: u32,
    /// Maximum estimated active VM frame/register-stack bytes, including nested
    /// host re-entry on the same ExecutionState.
    pub max_stack_bytes: usize,
    /// Maximum VM dispatches or compiler-accounted native work units between
    /// ordinary cancellation/deadline polls.
    ///
    /// Function entry, call boundaries, loop back-edges and potentially
    /// allocating/runtime operations are polled immediately. Native backends
    /// must report no more than this many completed work units at one poll.
    pub interrupt_poll_interval: u32,
    /// Optional host-controlled cancellation signal.
    pub cancellation: Option<CancellationToken>,
    /// Optional absolute deadline from the host monotonic clock.
    pub deadline: Option<Instant>,
    /// Optional time budget measured from the beginning of execute().
    pub time_budget: Option<Duration>,
    /// Global receiver supplied by an embedding host.
    pub global_this: Value,
    /// Whether the returned report should materialize the last instruction's
    /// full source/debug metadata.
    ///
    /// Disable this for hot production calls when the host does not consume
    /// source locations. This does not disable debugger events or host callback
    /// call-site metadata.
    pub capture_last_location: bool,
}

impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            instruction_budget: 1_000_000,
            max_call_depth: 256,
            max_stack_bytes: 8 * 1024 * 1024,
            interrupt_poll_interval: 64,
            cancellation: None,
            deadline: None,
            time_budget: None,
            global_this: Value::undefined(),
            capture_last_location: true,
        }
    }
}

/// Source and lexical metadata for one dispatched instruction.
#[derive(Clone, Debug)]
pub struct InstructionLocation {
    /// Stable function identity.
    pub function_id: String,
    /// Human-readable function name.
    pub function_name: String,
    /// Byte offset in the function code section.
    pub byte_offset: u32,
    /// Code-generation identity, if present.
    pub code_generation_id: Option<String>,
    /// Code-generation version, if present.
    pub code_generation_version: Option<String>,
    /// Source provenance record, when available.
    pub source: Option<JsonValue>,
    /// Source-file descriptor corresponding to the source provenance, when available.
    pub source_file: Option<JsonValue>,
    /// Lexical scopes covering this byte offset.
    pub lexical_scopes: Vec<JsonValue>,
    /// Variable storage locations covering this byte offset.
    pub variable_locations: Vec<JsonValue>,
}

/// Kind of activation in a mixed interpreter/native execution chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionFrameKind {
    /// Portable register-interpreter activation.
    Interpreter,
    /// Host callback entered from JavaScript.
    HostCallback,
    /// Native AOT activation registered through the shadow-frame ABI.
    Native,
}

/// Immutable entry in the mixed execution stack captured at a thrown completion.
#[derive(Clone, Debug)]
pub struct ExecutionFrameSnapshot {
    /// Kind of executing activation.
    pub kind: ExecutionFrameKind,
    /// Stable function or host capability identity.
    pub function_id: String,
    /// Human-readable function or callback name.
    pub function_name: String,
    /// Static lexical environment identity for an interpreter closure, when known.
    pub closure_context: Option<String>,
    /// Source location when the backend can provide one.
    pub location: Option<InstructionLocation>,
}

/// Opaque token for one active entry in the mixed execution stack.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionFrameToken(u64);

/// Completion and deterministic accounting for one execution.
#[derive(Clone, Debug)]
pub struct ExecutionReport {
    /// Normal, thrown or interrupted completion.
    pub completion: ExecutionCompletion,
    /// Mixed interpreter/native stack, populated when a throw escapes execution.
    pub stack_trace: Vec<ExecutionFrameSnapshot>,
    /// Number of dispatched VM instructions plus compiler-accounted native work units.
    pub instructions_executed: u64,
    /// Remaining instruction fuel.
    pub fuel_remaining: u64,
    /// Maximum VM call depth reached, including the entry frame.
    pub max_call_depth_reached: u32,
    /// Peak estimated active VM frame/register-stack bytes.
    pub max_stack_bytes_reached: usize,
    /// Source location of the last dispatched instruction.
    pub last_location: Option<InstructionLocation>,
}

/// Error deliberately raised by a host capability callback.
#[derive(Debug)]
pub enum HostError {
    /// Capability is not registered or is denied.
    Denied,
    /// The registry belongs to a different Runtime heap.
    WrongRuntime,
    /// Host propagates this JavaScript thrown value.
    Throw(Value),
    /// A Runtime heap operation failed during a host callback.
    Runtime(HeapError),
    /// A host callback panicked and the panic was contained at the boundary.
    Panicked,
    /// A host callback reported a transport or internal failure.
    CallbackFailed,
    /// A host callback returned a malformed completion record.
    InvalidCompletion,
}

/// Synchronous host capability dispatcher on the Runtime owner thread.
pub trait Host {
    /// Invokes a named capability with evaluated arguments.
    fn call(
        &mut self,
        heap: &mut Heap,
        capability: &str,
        arguments: &[Value],
    ) -> Result<Value, HostError>;

    /// Invokes a capability with access to the current execution session.
    ///
    /// Implementations that support nested JavaScript calls override this
    /// method. The default preserves the original synchronous Host contract.
    fn call_with_context(
        &mut self,
        context: &mut HostCallContext<'_>,
        capability: &str,
        arguments: &[Value],
    ) -> Result<HostCallCompletion, HostError> {
        self.call(context.heap, capability, arguments)
            .map(HostCallCompletion::Normal)
    }

    /// Invokes a registered host function by its generation-checked token.
    ///
    /// The default denies registered-function dispatch. Embedders must
    /// validate the token against their live host registry.
    fn call_registered_with_context(
        &mut self,
        _context: &mut HostCallContext<'_>,
        _function: HostFunctionToken,
        _arguments: &[Value],
    ) -> Result<HostCallCompletion, HostError> {
        Err(HostError::Denied)
    }

    /// Attempts a guarded native F64 entry for an ordinary JavaScript function call.
    ///
    /// Returning None means that no native entry is available or that a primitive
    /// guard did not match. The VM then executes the original verified OGMB body.
    /// Native entries use the active Runtime GC frame and execution-budget APIs.
    fn call_native_f64_with_context(
        &mut self,
        _context: &mut HostCallContext<'_>,
        _function_id: &str,
        _arguments: &[Value],
    ) -> Result<Option<HostCallCompletion>, HostError> {
        Ok(None)
    }

    /// Reports whether one native function has complete version-2 safepoint IDs
    /// and can therefore execute under an attached native debugger.
    ///
    /// Version-1 polling entries remain portable while debugging is active.
    fn native_f64_debug_polling_enabled(&self, _function_id: &str) -> bool {
        false
    }

    /// Registers native source/safepoint metadata before a debugger session activates.
    ///
    /// Hosts that own native functions can add their verified OGM-69 mappings here.
    /// The default has no native metadata; any v2 entry without a registered mapping
    /// remains on the portable interpreter during debug execution.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    fn register_native_debug_functions(
        &self,
        _debugger: &mut DebuggerSession,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Creates a host dispatcher that shares the same callback registry for reentrant calls.
    ///
    /// The default denies reentry. Implementations must return an independent
    /// dispatcher handle, not a second registry or a borrowed mutable alias.
    fn clone_for_reentrant_execution(&self) -> Option<Box<dyn Host>> {
        None
    }

    /// Finds the verified module that owns a JavaScript Function value.
    ///
    /// Embedders with multiple loaded modules override this to preserve the
    /// function's original code and closure environment during reentrant calls.
    fn module_for_callable(
        &self,
        _heap: &Heap,
        _callee: Value,
    ) -> Result<Option<Rc<ExecutableModule>>, InterpreterError> {
        Ok(None)
    }

    /// Reports whether a registered host function explicitly declares re-entry.
    fn registered_function_may_reenter(&self, _function: HostFunctionToken) -> bool {
        false
    }

    /// Returns stable identity and name metadata for one registered callback.
    fn registered_function_frame_info(
        &self,
        _function: HostFunctionToken,
    ) -> Option<(String, String)> {
        None
    }

    /// Reports whether a named host capability explicitly declares re-entry.
    fn capability_may_reenter(&self, _capability: &str) -> bool {
        false
    }

    /// Resolves the stable FNV-1a identity of a statically declared host capability.
    /// Implementations must reject collisions when registering capability names.
    fn capability_name_by_identity(&self, _identity: u64) -> Option<String> {
        None
    }

    /// Queues a settled Promise reaction as a host-driven ECMAScript PromiseJob.
    ///
    /// Embedders that implement the PromiseJobs contract override this method.
    /// The default rejects the intrinsic operation rather than running a
    /// reaction synchronously and violating ECMAScript microtask ordering.
    fn enqueue_promise_job(
        &mut self,
        _heap: &mut Heap,
        _reaction: PromiseReaction,
    ) -> Result<(), HostError> {
        Err(HostError::CallbackFailed)
    }
}

/// Observable result of one synchronous host callback.
#[derive(Clone, Copy, Debug)]
pub enum HostCallCompletion {
    /// The host returned a JavaScript value.
    Normal(Value),
    /// The host propagated a JavaScript thrown value.
    Throw(Value),
    /// The host observed the shared execution budget or cancellation.
    Interrupted(ExecutionInterruption),
}

/// Scoped access to the active interpreter execution.
///
/// A callback can run another verified module using the same Runtime heap,
/// instruction budget, cancellation token and call-depth accounting. The
/// caller's VM frames remain rooted while the nested execution is active.
pub struct HostCallContext<'a> {
    heap: &'a mut Heap,
    state: &'a mut ExecutionState,
    debugger: Option<&'a mut DebuggerSession>,
    options: &'a ExecutionOptions,
    parent_depth: u32,
    this_value: Value,
    module: Option<&'a ExecutableModule>,
    reentrant_host: Option<Box<dyn Host>>,
    reentrant_allowed: bool,
    call_site: Option<(&'a FunctionImage, u32)>,
    call_site_location: Option<InstructionLocation>,
    call_site_cache: OnceCell<Option<InstructionLocation>>,
}

/// Opaque temporary Runtime root created by a synchronous host callback.
///
/// The token is generation-checked, belongs to the active Runtime and exposes
/// neither Value bits nor a GC cell/object pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HostCallRoot(HostHandle);

impl HostCallRoot {
    /// Converts this owner-thread root token to its opaque heap handle.
    ///
    /// The returned handle contains no JavaScript value bits or object address.
    /// It must be resolved/released only by the Runtime that created it.
    #[must_use]
    pub fn into_host_handle(self) -> HostHandle {
        self.0
    }
}

/// A callback-scoped, GC-rooted JavaScript value borrow.
///
/// The wrapper owns a temporary Runtime root and borrows the heap mutably.
/// It cannot be transferred to another thread:
///
/// ```compile_fail
/// use ogma_interpreter::{HostCallContext, HostError, ScopedHostValue};
/// use ogma_runtime::Value;
/// fn require_send<T: Send>(_: T) {}
/// fn check(context: &mut HostCallContext<'_>, value: Value) {
///     let _ = context.with_scoped_value(value, |borrow| {
///         require_send(borrow);
///         Ok::<(), HostError>(())
///     });
/// }
/// ```
///
/// A reference to the borrowed UTF-16 slice cannot escape the scope:
///
/// ```compile_fail
/// use ogma_interpreter::{HostCallContext, HostError};
/// use ogma_runtime::Value;
/// fn leak<'a>(context: &mut HostCallContext<'_>, value: Value) -> &'a [u16] {
///     context.with_scoped_value(value, |borrow| {
///         borrow
///             .with_string_utf16(|units| units)
///             .map_err(HostError::Runtime)
///     }).expect("scoped read")
/// }
/// ```
///
/// Reentrant use of the HostCallContext is rejected while the scoped borrow is live:
///
/// ```compile_fail
/// use ogma_interpreter::{HostCallContext, HostError};
/// use ogma_runtime::Value;
/// fn cannot_reenter(context: &mut HostCallContext<'_>, value: Value) {
///     let _ = context.with_scoped_value(value, |_borrow| {
///         let _ = context.create_object();
///         Ok::<(), HostError>(())
///     });
/// }
/// ```
/// It cannot outlive the callback scope, is not Send/Sync, and deliberately
/// exposes no operation that can execute JavaScript while the borrow is live.
pub struct ScopedHostValue<'scope> {
    heap: &'scope mut Heap,
    handle: Option<HostHandle>,
}

impl ScopedHostValue<'_> {
    /// Returns the JavaScript value category while the temporary root is live.
    pub fn value_type(&self) -> Result<ValueType, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        self.heap.resolve_host_handle(handle).map(Value::value_type)
    }

    /// Returns the Number value, if this scoped value is a Number.
    pub fn as_number(&self) -> Result<Option<f64>, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        self.heap.resolve_host_handle(handle).map(Value::as_number)
    }

    /// Returns the Boolean value, if this scoped value is a Boolean.
    pub fn as_boolean(&self) -> Result<Option<bool>, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        self.heap.resolve_host_handle(handle).map(Value::as_boolean)
    }

    /// Returns whether this scoped value is JavaScript null.
    pub fn is_null(&self) -> Result<bool, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        self.heap.resolve_host_handle(handle).map(Value::is_null)
    }

    /// Returns whether this scoped value is JavaScript undefined.
    pub fn is_undefined(&self) -> Result<bool, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        self.heap
            .resolve_host_handle(handle)
            .map(Value::is_undefined)
    }

    /// Runs a synchronous read-only borrow of the exact UTF-16 string units.
    ///
    /// The callback receives no Runtime or execution context, so it cannot
    /// re-enter JavaScript while the slice is borrowed. Its result cannot
    /// contain a reference tied to the callback's temporary slice.
    pub fn with_string_utf16<R>(&self, callback: impl FnOnce(&[u16]) -> R) -> Result<R, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        let value = self.heap.resolve_host_handle(handle)?;
        let units = self.heap.string_utf16(value)?;
        Ok(callback(units))
    }

    /// Borrows an own data property through a nested scoped root.
    ///
    /// No transient Value or heap reference escapes this callback. The child
    /// root is released on success, error or unwind.
    pub fn with_own_property<R>(
        &mut self,
        name: &str,
        operation: impl FnOnce(&mut ScopedHostValue<'_>) -> Result<R, HeapError>,
    ) -> Result<Option<R>, HeapError> {
        let handle = self.handle.ok_or(HeapError::StaleHostHandle)?;
        let object = self.heap.resolve_host_handle(handle)?;
        let key = self.heap.intern_property_key(name)?;
        let Some(descriptor) = self.heap.get_own_property_descriptor(object, key)? else {
            return Ok(None);
        };
        let child = self.heap.retain_host_value(descriptor.value)?;
        let mut scoped = ScopedHostValue {
            heap: self.heap,
            handle: Some(child),
        };
        let result = operation(&mut scoped);
        let cleanup = scoped.close();
        match (result, cleanup) {
            (Ok(value), Ok(())) => Ok(Some(value)),
            (Err(error), Ok(())) => Err(error),
            (_, Err(error)) => Err(error),
        }
    }

    /// Explicitly closes the borrow and releases its temporary GC root.
    pub fn close(mut self) -> Result<(), HeapError> {
        let handle = self.handle.take().ok_or(HeapError::StaleHostHandle)?;
        self.heap.release_host_handle(handle)
    }
}

impl Drop for ScopedHostValue<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.heap.release_host_handle(handle);
        }
    }
}

impl HostCallContext<'_> {
    /// Returns the verified source/debug metadata of the VM instruction that entered this callback.
    ///
    /// The value is absent for callbacks created outside active JavaScript
    /// execution, including asynchronous completion contexts.
    #[must_use]
    pub fn call_site(&self) -> Option<&InstructionLocation> {
        self.call_site_cache
            .get_or_init(|| {
                self.call_site_location.clone().or_else(|| {
                    self.call_site
                        .and_then(|(image, offset)| image.location(offset))
                })
            })
            .as_ref()
    }

    fn caller_function_id(&self) -> Option<String> {
        self.call_site
            .map(|(image, _)| image.id.clone())
            .or_else(|| self.state.current_interpreter_function_id())
    }

    /// Runs a short-lived owner-thread conversion context for an asynchronous host completion.
    ///
    /// This context has no active JavaScript activation and a zero nested-call
    /// depth budget. It may allocate/convert Runtime values, but cannot re-enter
    /// JavaScript. The caller must root any managed value returned by `operation`
    /// before performing another allocating operation.
    pub fn with_completion_context<R>(
        heap: &mut Heap,
        operation: impl FnOnce(&mut HostCallContext<'_>) -> R,
    ) -> R {
        let options = ExecutionOptions {
            max_call_depth: 0,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options)
            .expect("default asynchronous completion execution options are valid");
        let mut context = HostCallContext {
            heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 0,
            this_value: Value::undefined(),
            module: None,
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: None,
            call_site_cache: OnceCell::new(),
        };
        operation(&mut context)
    }

    /// Allocates a pending ECMAScript Promise in the active Runtime.
    pub fn create_pending_promise(&mut self) -> Result<Value, HeapError> {
        self.heap.promise_pending()
    }

    /// Allocates an already rejected Promise in the active Runtime.
    pub fn create_rejected_promise(&mut self, reason: Value) -> Result<Value, HeapError> {
        self.heap.promise_reject(reason)
    }

    /// Charges host-owned task state against the active Runtime heap quota.
    pub fn charge_external_memory(
        &mut self,
        bytes: usize,
    ) -> Result<ExternalMemoryCharge, HeapError> {
        self.heap.charge_external_memory(bytes)
    }

    /// Releases an external-memory charge previously acquired from this context.
    pub fn release_external_memory(
        &mut self,
        charge: ExternalMemoryCharge,
    ) -> Result<(), HeapError> {
        self.heap.release_external_memory(charge)
    }

    /// Returns whether a value is a Promise allocated by this Runtime.
    #[must_use]
    pub fn is_promise(&self, value: Value) -> bool {
        self.heap.is_promise(value)
    }

    /// Returns whether a Runtime-managed Promise is still pending.
    #[must_use]
    pub fn is_pending_promise(&self, value: Value) -> bool {
        matches!(
            self.heap.promise_state(value),
            Ok(ogma_runtime::PromiseState::Pending)
        )
    }

    /// Creates a plain ECMAScript object in the active Runtime.
    pub fn create_object(&mut self) -> Result<Value, HeapError> {
        self.heap.allocate_object()
    }

    /// Reads an own data property, returning undefined when the key is absent.
    ///
    /// Inherited properties are intentionally ignored by Rust record conversion.
    pub fn read_own_property(&mut self, object: Value, name: &str) -> Result<Value, HeapError> {
        if object.value_type() != ValueType::Object {
            return Err(HeapError::InvalidObjectKind);
        }
        let key = self.heap.intern_property_key(name)?;
        Ok(self
            .heap
            .get_own_property_descriptor(object, key)?
            .map_or_else(Value::undefined, |descriptor| descriptor.value))
    }

    /// Defines an own enumerable, writable and configurable data property.
    pub fn define_own_data_property(
        &mut self,
        object: Value,
        name: &str,
        value: Value,
    ) -> Result<(), HeapError> {
        if object.value_type() != ValueType::Object {
            return Err(HeapError::InvalidObjectKind);
        }
        let key = self.heap.intern_property_key(name)?;
        if self.heap.define_own_property(
            object,
            key,
            PropertyDescriptor::data(value, true, true, true),
        )? {
            Ok(())
        } else {
            Err(HeapError::ReadOnlyProperty)
        }
    }

    /// Allocates an empty dense JavaScript Array in the active Runtime.
    pub fn create_array(&mut self) -> Result<Value, HeapError> {
        self.heap.allocate_array()
    }

    /// Returns the current length of a managed JavaScript Array.
    pub fn array_length(&self, array: Value) -> Result<u32, HeapError> {
        self.heap.array_length(array)
    }

    /// Reads an indexed element from a managed JavaScript Array.
    pub fn read_array_element(&mut self, array: Value, index: u32) -> Result<Value, HeapError> {
        self.heap.read_array_element(array, index)
    }

    /// Writes an indexed element to a managed JavaScript Array.
    pub fn write_array_element(
        &mut self,
        array: Value,
        index: u32,
        value: Value,
    ) -> Result<(), HeapError> {
        self.heap.write_array_element(array, index, value)
    }

    /// Appends one value to a managed JavaScript Array.
    pub fn push_array(&mut self, array: Value, value: Value) -> Result<(), HeapError> {
        let length = self.heap.array_length(array)?;
        self.write_array_element(array, length, value)
    }

    /// Reads an own or inherited JavaScript data property.
    pub fn read_property(&mut self, object: Value, name: &str) -> Result<Value, HeapError> {
        let key = self.heap.intern_property_key(name)?;
        self.heap.get_property(object, key)
    }

    /// Writes a JavaScript data property, honoring inherited/read-only descriptors.
    pub fn write_property(
        &mut self,
        object: Value,
        name: &str,
        value: Value,
    ) -> Result<(), HeapError> {
        let key = self.heap.intern_property_key(name)?;
        self.heap.set_property_or_throw(object, key, value)
    }

    /// Converts a JavaScript value to Number using the active Runtime semantics.
    pub fn to_number(&mut self, value: Value) -> Result<f64, HeapError> {
        self.heap.to_number(value)
    }

    /// Compares two values using ECMAScript SameValueZero semantics.
    pub fn same_value_zero(&self, left: Value, right: Value) -> Result<bool, HeapError> {
        self.heap.same_value_zero(left, right)
    }

    /// Runs an operation with an object rooted across allocations and collections.
    ///
    /// The root is released on both success and error. The returned Value is
    /// transient; the host-call dispatcher roots normal/throw completions.
    pub fn with_rooted_object<R>(
        &mut self,
        operation: impl FnOnce(&mut Self, Value) -> Result<R, HostError>,
    ) -> Result<R, HostError> {
        let object = self.heap.allocate_object().map_err(HostError::Runtime)?;
        let root = self
            .heap
            .retain_host_value(object)
            .map(HostCallRoot)
            .map_err(HostError::Runtime)?;
        // The temporary root must be released even when a user-supplied
        // conversion closure panics. Re-throw only after cleanup so the
        // existing host callback boundary can translate the panic to Panicked.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(self, object)));
        let cleanup = self.heap.release_host_handle(root.0);
        match (result, cleanup) {
            (Ok(Ok(value)), Ok(())) => Ok(value),
            (Ok(Err(error)), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(HostError::Runtime(error)),
            (Err(payload), _) => std::panic::resume_unwind(payload),
        }
    }

    /// Creates a TypeError throw payload using the Runtime's prefixed-string convention.
    pub fn type_error(&mut self, message: &str) -> HostError {
        match self.create_string(&format!("TypeError: {message}")) {
            Ok(value) => HostError::Throw(value),
            Err(error) => HostError::Runtime(error),
        }
    }

    /// Creates a RangeError throw payload using the Runtime's prefixed-string convention.
    pub fn range_error(&mut self, message: &str) -> HostError {
        match self.create_string(&format!("RangeError: {message}")) {
            Ok(value) => HostError::Throw(value),
            Err(error) => HostError::Runtime(error),
        }
    }

    /// Borrows a value for one synchronous scope without exposing execution access.
    ///
    /// No JavaScript callback, nested execution, allocation or collection can be
    /// requested through the scoped wrapper. Its GC root is released on exit.
    pub fn with_scoped_value<R>(
        &mut self,
        value: Value,
        operation: impl FnOnce(&mut ScopedHostValue<'_>) -> Result<R, HostError>,
    ) -> Result<R, HostError> {
        let handle = self
            .heap
            .retain_host_value(value)
            .map_err(HostError::Runtime)?;
        let mut scoped = ScopedHostValue {
            heap: self.heap,
            handle: Some(handle),
        };
        let result = operation(&mut scoped);
        let cleanup = scoped.close();
        match (result, cleanup) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) => Err(error),
            (_, Err(error)) => Err(HostError::Runtime(error)),
        }
    }

    /// Returns whether this host callback is part of a debugged execution.
    #[must_use]
    pub fn debugger_attached(&self) -> bool {
        self.debugger.is_some()
    }

    /// Returns the JavaScript receiver supplied to this host function call.
    ///
    /// Calls emitted by static host-capability instructions use undefined;
    /// ordinary JavaScript calls preserve their call-site receiver.
    #[must_use]
    pub const fn this_value(&self) -> Value {
        self.this_value
    }

    /// Pushes a native activation into the shared mixed execution stack.
    ///
    /// The returned token must be removed in LIFO order before the native frame
    /// is left. Native source locations remain absent until native debug maps
    /// are supplied by the owning backend.
    pub fn push_native_execution_frame(
        &mut self,
        function_id: u64,
        native_frame: NativeFrameToken,
    ) -> Result<ExecutionFrameToken, InterpreterError> {
        if self.heap.native_frame_function_id(native_frame)? != function_id {
            return Err(InterpreterError::InvalidExecutionFrame);
        }
        // Reentrant C callbacks created by execute_callable_with_state retain
        // their source location but do not carry a direct FunctionImage call_site.
        // Recover the nearest active interpreter frame from the shared execution
        // journal so native source fallback remains paired with its real caller.
        let caller_function_id = self.caller_function_id();
        let token = self.state.push_frame(ExecutionFrameSnapshot {
            kind: ExecutionFrameKind::Native,
            function_id: format!("native:{function_id}"),
            function_name: format!("native function {function_id}"),
            closure_context: None,
            // A caller location is transition-site metadata, not a native PC mapping.
            // Native PC breakpoints/stepping use the registered native source ranges only.
            location: self.call_site().cloned(),
        })?;
        let active = self
            .state
            .call_stack
            .last_mut()
            .ok_or(InterpreterError::InvalidExecutionFrame)?;
        active.native_frame_token = Some(native_frame);
        active.caller_function_id = caller_function_id;
        Ok(token)
    }

    /// Services debugger control at an already-published native GC and budget safe point.
    ///
    /// Native code must publish the exact root map and complete the shared budget
    /// poll before calling this method. The call may block while the IDE inspects
    /// the mixed stack or resumes execution.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn debug_native_safepoint(
        &mut self,
        function_id: u64,
        safepoint_id: u32,
        native_offset: u32,
    ) -> Result<(), InterpreterError> {
        if let Some(debugger) = self.debugger.as_deref_mut() {
            let native_frame = self
                .state
                .call_stack
                .last()
                .filter(|frame| frame.snapshot.kind == ExecutionFrameKind::Native)
                .and_then(|frame| frame.native_frame_token)
                .ok_or(InterpreterError::InvalidExecutionFrame)?;
            debugger
                .before_native_instruction(
                    self.heap,
                    self.state,
                    native_frame,
                    function_id,
                    safepoint_id,
                    native_offset,
                )
                .map_err(|error| InterpreterError::Debugger(error.to_string()))?;
        }
        Ok(())
    }

    /// Resolves and services a native debugger poll using the registered OGM-69
    /// final-address map for this OGM-65 safepoint ID.
    ///
    /// This lets generated native code keep the stable, backend-neutral safepoint
    /// ID in its root/budget ABI. The final machine offset is looked up from the
    /// matching debugger metadata after linking; no guessed instruction offsets
    /// are accepted. This strict entry is used only after a v2 native function has
    /// been admitted for debug execution because its complete metadata was registered.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn debug_native_safepoint_by_id(
        &mut self,
        function_id: u64,
        safepoint_id: u32,
    ) -> Result<(), InterpreterError> {
        let debugger = self.debugger.as_deref_mut().ok_or_else(|| {
            InterpreterError::Debugger(
                "native debug-poll callback has no active DebuggerSession".to_owned(),
            )
        })?;
        let native_offset = debugger
            .native_offset_for_safepoint(function_id, safepoint_id)
            .map_err(|error| InterpreterError::Debugger(error.to_string()))?
            .ok_or_else(|| {
                InterpreterError::Debugger(format!(
                    "native debug-poll function {function_id} has no registered OGM-69 metadata"
                ))
            })?;
        self.debug_native_safepoint(function_id, safepoint_id, native_offset)
    }

    /// Services an ordinary native ABI poll only when this native frame has a
    /// registered OGM-69 source/safepoint map. Generic C callbacks are allowed to
    /// run without debugger metadata; the dedicated v2 AOT entry uses the strict
    /// resolver above after preflight admission.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn debug_native_safepoint_if_registered(
        &mut self,
        function_id: u64,
        safepoint_id: u32,
    ) -> Result<bool, InterpreterError> {
        let native_offset = match self.debugger.as_deref() {
            Some(debugger) => debugger
                .native_offset_for_safepoint(function_id, safepoint_id)
                .map_err(|error| InterpreterError::Debugger(error.to_string()))?,
            None => None,
        };
        let Some(native_offset) = native_offset else {
            return Ok(false);
        };
        self.debug_native_safepoint(function_id, safepoint_id, native_offset)?;
        Ok(true)
    }

    /// Verifies that a native activation is the current mixed-stack top.
    ///
    /// The embedding boundary uses this preflight before releasing the
    /// corresponding GC shadow-root frame, preventing a partial LIFO leave.
    pub fn validate_native_execution_frame(
        &self,
        token: ExecutionFrameToken,
    ) -> Result<(), InterpreterError> {
        self.state.validate_top_frame(token)
    }

    /// Removes a native activation previously pushed by this callback.
    pub fn pop_native_execution_frame(
        &mut self,
        token: ExecutionFrameToken,
    ) -> Result<(), InterpreterError> {
        self.state.validate_top_frame(token)?;
        #[cfg(any(debug_assertions, feature = "debugger"))]
        let frame_id = self
            .state
            .call_stack
            .last()
            .ok_or(InterpreterError::InvalidExecutionFrame)?
            .id;
        self.state.pop_frame(token)?;
        #[cfg(any(debug_assertions, feature = "debugger"))]
        if let Some(debugger) = self.debugger.as_deref_mut() {
            debugger.frame_exited(frame_id);
        }
        Ok(())
    }

    /// Charges completed Runtime-helper or generated-native work to the
    /// invocation's shared instruction budget and checks cancellation/deadline.
    ///
    /// `completed_work_units` is the number of deterministic logical work
    /// units completed since the preceding poll. It is not a count of physical
    /// CPU instructions or elapsed time and must not exceed
    /// `interrupt_poll_interval`. The interruption is latched in the shared
    /// execution state so legacy Return/Throw-only callback adapters cannot
    /// swallow it.
    pub fn poll_execution_work(
        &mut self,
        completed_work_units: u64,
        will_continue: bool,
    ) -> Result<Option<ExecutionInterruption>, ExecutionPollError> {
        self.state.poll_native_execution(
            completed_work_units,
            will_continue,
            self.options.interrupt_poll_interval,
        )
    }

    /// Charges compiler-accounted Core IR work in generated native code.
    ///
    /// The work units must correspond to completed canonical Core IR
    /// operations/edges, not physical CPU instructions.
    pub fn poll_native_execution(
        &mut self,
        completed_work_units: u64,
        will_continue: bool,
    ) -> Result<Option<ExecutionInterruption>, NativeExecutionPollError> {
        self.poll_execution_work(completed_work_units, will_continue)
    }

    /// Allocates a JavaScript String in the active Runtime.
    ///
    /// The returned Value is transient. Retain it with `retain_value` before
    /// performing another operation that may allocate or collect.
    pub fn create_string(&mut self, text: &str) -> Result<Value, HeapError> {
        self.heap.allocate_string(text)
    }

    /// Allocates a JavaScript String from exact UTF-16 code units.
    ///
    /// Unlike Rust strings, UTF-16 input may contain lone surrogates. This is
    /// useful when an embedder must preserve the exact JavaScript string value.
    pub fn create_string_utf16(&mut self, units: &[u16]) -> Result<Value, HeapError> {
        self.heap.allocate_string_utf16(units)
    }

    /// Borrows the exact UTF-16 code units of a managed JavaScript String.
    ///
    /// The returned slice preserves unpaired surrogates and cannot outlive
    /// this synchronous callback context.
    pub fn string_utf16(&self, value: Value) -> Result<&[u16], HeapError> {
        self.heap.string_utf16(value)
    }

    /// Runs tracing collection while preserving all currently registered roots.
    pub fn collect(&mut self) -> Result<CollectionReport, HeapError> {
        self.heap.collect()
    }

    /// Retains a value as a callback-local root until it is explicitly released.
    pub fn retain_value(&mut self, value: Value) -> Result<HostCallRoot, HeapError> {
        self.heap.retain_host_value(value).map(HostCallRoot)
    }

    /// Resolves a callback-local root to a transient Runtime value.
    ///
    /// Retain the returned value again before another allocation if it must
    /// remain live after the current callback scope changes.
    pub fn resolve_root(&self, root: HostCallRoot) -> Result<Value, HeapError> {
        self.heap.resolve_host_handle(root.0)
    }

    /// Releases a callback-local root and invalidates its generation.
    pub fn release_root(&mut self, root: HostCallRoot) -> Result<(), HeapError> {
        self.heap.release_host_handle(root.0)
    }

    /// Registers a native AOT shadow-root frame in the shared Runtime heap.
    pub fn enter_native_frame(
        &mut self,
        descriptor: NativeFrameDescriptor,
        entry_safepoint: u32,
        roots: &[(u32, Value)],
    ) -> Result<NativeFrameToken, HeapError> {
        self.heap
            .enter_native_frame(descriptor, entry_safepoint, roots)
    }

    /// Publishes the exact managed roots live at a native safepoint.
    pub fn publish_native_safepoint(
        &mut self,
        frame: NativeFrameToken,
        safepoint: u32,
        roots: &[(u32, Value)],
    ) -> Result<(), HeapError> {
        self.heap.publish_native_safepoint(frame, safepoint, roots)
    }

    /// Returns the declared exact live-slot set at a native safepoint.
    pub fn native_safepoint_slots(
        &self,
        frame: NativeFrameToken,
        safepoint: u32,
    ) -> Result<&[u32], HeapError> {
        self.heap.native_safepoint_slots(frame, safepoint)
    }

    /// Unregisters the top native frame and releases its roots exactly once.
    pub fn leave_native_frame(&mut self, frame: NativeFrameToken) -> Result<(), HeapError> {
        self.heap.leave_native_frame(frame)
    }

    /// Resolves a managed value from a currently published native root slot.
    pub fn native_frame_root(
        &self,
        frame: NativeFrameToken,
        slot: u32,
    ) -> Result<Value, HeapError> {
        self.heap.native_frame_root(frame, slot)
    }

    /// Executes a function in another verified module as a nested activation.
    ///
    /// `entry_function_id` is the stable identity returned by `module.functions()`.
    /// This reuses the current Runtime heap and the same execution budget. The
    /// nested call depth is one greater than the host-calling activation.
    pub fn execute_nested<H: Host>(
        &mut self,
        module: &ExecutableModule,
        entry_function_id: &str,
        arguments: &[Value],
        host: &mut H,
    ) -> Result<ExecutionCompletion, InterpreterError> {
        let entry_depth =
            self.parent_depth
                .checked_add(1)
                .ok_or(InterpreterError::CallDepthExceeded {
                    limit: self.options.max_call_depth,
                })?;
        module.execute_with_state(
            self.heap,
            entry_function_id,
            arguments,
            host,
            self.options,
            self.state,
            entry_depth,
            self.debugger.as_deref_mut(),
        )
    }

    /// Constructs a JavaScript Function value in the active module and Runtime.
    ///
    /// This is the reentrant counterpart of the ordinary VM Construct operation.
    /// It preserves constructor-owned module/closure state, uses the constructor's
    /// prototype property, passes the new instance as this, applies the ECMAScript
    /// object-return override rule, and shares fuel, cancellation, deadline and depth.
    ///
    /// Arrow functions are rejected because they are not constructable. The newly
    /// allocated instance is held in a callback-local GC root until the nested
    /// execution has completed, including error and unwind paths.
    pub fn construct_function(
        &mut self,
        constructor: Value,
        arguments: &[Value],
    ) -> Result<ExecutionCompletion, InterpreterError> {
        if !self.heap.is_constructable_function(constructor)? {
            return Err(InterpreterError::Runtime(HeapError::NotCallable));
        }

        let prototype_key = self.heap.intern_property_key("prototype")?;
        let prototype = self.heap.get_property(constructor, prototype_key)?;
        let prototype = matches!(
            prototype.value_type(),
            ValueType::Object | ValueType::Function
        )
        .then_some(prototype);

        let instance = self.heap.allocate_object()?;
        let instance_root = self.retain_value(instance)?;
        let execution = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !self.heap.set_prototype_of(instance, prototype)? {
                return Err(InterpreterError::Runtime(HeapError::PrototypeCycle));
            }
            self.call_function(constructor, instance, arguments)
        }));
        let cleanup = self.release_root(instance_root);

        match execution {
            Ok(Ok(ExecutionCompletion::Return(value))) => {
                cleanup?;
                if matches!(value.value_type(), ValueType::Object | ValueType::Function) {
                    Ok(ExecutionCompletion::Return(value))
                } else {
                    Ok(ExecutionCompletion::Return(instance))
                }
            }
            Ok(Ok(
                completion @ (ExecutionCompletion::Throw(_) | ExecutionCompletion::Interrupted(_)),
            )) => {
                cleanup?;
                Ok(completion)
            }
            Ok(Err(error)) => {
                cleanup?;
                Err(error)
            }
            Err(payload) => {
                let _ = cleanup;
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// Invokes a statically linked host capability from the active callback.
    ///
    /// The identity is the FNV-1a hash of the exact registered capability name.
    /// Resolution, capability masks, callback effects, exception-stack tracking,
    /// cancellation, deadlines and instruction fuel remain in the shared Host
    /// registry and ExecutionState. Unknown identities fail closed.
    pub fn call_host_capability(
        &mut self,
        capability_identity: u64,
        arguments: &[Value],
    ) -> Result<HostCallCompletion, HostError> {
        if !self.reentrant_allowed {
            return Err(HostError::Denied);
        }
        let mut host = self
            .reentrant_host
            .as_deref()
            .and_then(Host::clone_for_reentrant_execution)
            .ok_or(HostError::Denied)?;
        let capability = host
            .capability_name_by_identity(capability_identity)
            .ok_or(HostError::Denied)?;
        invoke_host_capability(&mut *host, self, &capability, arguments)
    }

    /// Invokes a JavaScript Function value in the active module and Runtime.
    ///
    /// This is the reentrant counterpart of the ordinary VM Call operation.
    /// It preserves the closure environment, explicit receiver, shared host
    /// registry, instruction budget, cancellation token and execution stack.
    pub fn call_function(
        &mut self,
        callee: Value,
        this_value: Value,
        arguments: &[Value],
    ) -> Result<ExecutionCompletion, InterpreterError> {
        if !self.reentrant_allowed {
            return Err(InterpreterError::ReentrantCallUnavailable);
        }
        let host = self
            .reentrant_host
            .as_deref_mut()
            .ok_or(InterpreterError::ReentrantCallUnavailable)?;
        let module = if self.heap.host_function_token(callee)?.is_some() {
            self.module
                .ok_or(InterpreterError::ReentrantCallUnavailable)?
        } else {
            let current = self
                .module
                .ok_or(InterpreterError::ReentrantCallUnavailable)?;
            if current.contains_callable(self.heap, callee)? {
                current
            } else {
                // The registry resolver keeps closures tied to the module that
                // created them, even when they are passed across loaded modules.
                let resolved = host.module_for_callable(self.heap, callee)?.ok_or(
                    InterpreterError::MissingFunction(
                        "no loaded module owns the reentrant Function".to_owned(),
                    ),
                )?;
                return resolved.execute_callable_with_state(
                    self.heap,
                    callee,
                    this_value,
                    arguments,
                    host,
                    self.options,
                    self.state,
                    self.parent_depth.checked_add(1).ok_or(
                        InterpreterError::CallDepthExceeded {
                            limit: self.options.max_call_depth,
                        },
                    )?,
                    self.debugger.as_deref_mut(),
                );
            }
        };
        let entry_depth =
            self.parent_depth
                .checked_add(1)
                .ok_or(InterpreterError::CallDepthExceeded {
                    limit: self.options.max_call_depth,
                })?;
        module.execute_callable_with_state(
            self.heap,
            callee,
            this_value,
            arguments,
            host,
            self.options,
            self.state,
            entry_depth,
            self.debugger.as_deref_mut(),
        )
    }

    /// Returns the host-selected execution options shared by nested calls.
    #[must_use]
    pub const fn options(&self) -> &ExecutionOptions {
        self.options
    }

    /// Returns the unique identity of the Runtime heap executing this callback.
    ///
    /// Embedding registries use this to reject cross-Runtime dispatch before
    /// exposing callback-scoped handles.
    #[must_use]
    pub const fn heap_identity(&self) -> u64 {
        self.heap.identity()
    }

    /// Returns the active activation depth.
    #[must_use]
    pub const fn call_depth(&self) -> u32 {
        self.parent_depth
    }
}

/// Host implementation which denies every capability call.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHost;

impl Host for NoHost {
    fn call(
        &mut self,
        _heap: &mut Heap,
        _capability: &str,
        _arguments: &[Value],
    ) -> Result<Value, HostError> {
        Err(HostError::Denied)
    }
}

/// Artifact loading, Runtime or resource failure.
#[derive(Debug)]
pub enum InterpreterError {
    /// Portable bytecode verification failed.
    Bytecode(Vec<Diagnostic>),
    /// Artifact metadata is inconsistent or unsupported.
    InvalidMetadata(String),
    /// Duplicate stable function identity.
    DuplicateFunction(String),
    /// Closure target or invoked Runtime function is absent from the module.
    MissingFunction(String),
    /// Shared Runtime operation failed.
    Runtime(HeapError),
    /// Host capability was denied.
    HostCapabilityDenied(String),
    /// A host registry was invoked with a different Runtime heap.
    HostRuntimeMismatch,
    /// A Rust host callback panicked; the panic did not unwind through the VM.
    HostCallbackPanicked,
    /// A host callback failed independently of capability authorization.
    HostCallbackFailed,
    /// A C host callback returned an invalid completion record.
    InvalidHostCompletion,
    /// The active host boundary has no module/dispatcher that supports reentrant JS calls.
    ReentrantCallUnavailable,
    /// An internal execution-frame token was popped out of LIFO order.
    InvalidExecutionFrame,
    /// Invalid register or internal register category.
    InvalidRegister(u16),
    /// Missing constant-pool item.
    InvalidConstant(u32),
    /// Constant category is not represented by the current Runtime Value model.
    UnsupportedConstant(ConstantKind),
    /// Operation is outside the current synchronous M1 subset.
    UnsupportedOperation(&'static str),
    /// Host or artifact call-depth ceiling was exceeded.
    CallDepthExceeded {
        /// Maximum permitted active VM frame depth.
        limit: u32,
    },
    /// The estimated active VM frame/register stack exceeded its configured quota.
    StackQuotaExceeded {
        /// Configured maximum active stack bytes.
        limit_bytes: usize,
        /// Required bytes at the attempted frame entry.
        requested_bytes: usize,
    },
    /// Invalid execution configuration.
    InvalidOptions(&'static str),
    /// Invalid branch target or VM continuation.
    InvalidControlFlow(u32),
    /// Stable Runtime identity space was exhausted.
    IdentitySpaceExceeded,
    /// The Context already retains its configured maximum number of modules.
    ModuleLimitExceeded {
        /// Maximum number of modules retained by one Context.
        limit: usize,
    },
    /// The owner-thread Debugger adapter rejected a command or inspection request.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    Debugger(String),
}

impl fmt::Display for InterpreterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for InterpreterError {}

impl From<HeapError> for InterpreterError {
    fn from(error: HeapError) -> Self {
        Self::Runtime(error)
    }
}

/// Public identity of one function in a verified executable module.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutableFunctionInfo {
    /// Stable function identity used by interpreter entry points.
    pub id: String,
    /// Human-readable source-level function name.
    pub name: String,
}

/// The importer and exporter binding identities used to link one ESM import.
#[derive(Clone, Copy, Debug)]
pub struct ModuleBindingLink<'a> {
    /// Canonical module environment ID that owns the import slot.
    pub importer_environment_id: &'a str,
    /// Canonical binding ID of the local import slot.
    pub importer_binding_id: &'a str,
    /// Pre-instantiated importer lexical environment.
    pub importer_environment: LexicalEnvironment,
    /// Canonical module environment ID that owns the exported slot.
    pub exporter_environment_id: &'a str,
    /// Canonical binding ID of the exported slot.
    pub exporter_binding_id: &'a str,
    /// Pre-instantiated exporter lexical environment.
    pub exporter_environment: LexicalEnvironment,
}

/// Immutable collection of independently verified OGMB function artifacts.
///
/// The loader accepts serialized bytes and re-runs verification. Caller-
/// supplied decoded instructions and Core IR are never execution inputs.
pub struct ExecutableModule {
    functions: BTreeMap<String, Rc<FunctionImage>>,
    runtime_functions: HashMap<u32, String>,
    binding_ids: HashMap<(String, String), BindingId>,
}

impl ExecutableModule {
    /// Loads one or more serialized OGMB function artifacts.
    pub fn load<I, B>(artifacts: I) -> Result<Self, InterpreterError>
    where
        I: IntoIterator<Item = B>,
        B: AsRef<[u8]>,
    {
        Self::load_with_function_id_range(artifacts)
    }

    fn load_with_function_id_range<I, B>(artifacts: I) -> Result<Self, InterpreterError>
    where
        I: IntoIterator<Item = B>,
        B: AsRef<[u8]>,
    {
        let mut raw_functions = BTreeMap::<String, RawFunction>::new();
        for bytes in artifacts {
            let verified = verify_register_artifact_from_manifest(bytes.as_ref())
                .map_err(InterpreterError::Bytecode)?;
            let raw = RawFunction::parse(verified)?;
            if raw_functions.contains_key(&raw.id) {
                return Err(InterpreterError::DuplicateFunction(raw.id));
            }
            raw_functions.insert(raw.id.clone(), raw);
        }
        if raw_functions.is_empty() {
            return Err(InterpreterError::InvalidMetadata(
                "an executable module requires at least one function artifact".to_owned(),
            ));
        }

        let mut environments = HashMap::<String, String>::new();
        for (function_id, function) in &raw_functions {
            if environments
                .insert(function.environment_id.clone(), function_id.clone())
                .is_some()
            {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "duplicate lexical environment identity {:?}",
                    function.environment_id
                )));
            }
        }
        for function in raw_functions.values() {
            let parent = match function.parent_environment.as_deref() {
                Some(parent_environment) => {
                    let parent_id = environments.get(parent_environment).ok_or_else(|| {
                        InterpreterError::InvalidMetadata(format!(
                            "function {:?} refers to missing parent environment {:?}",
                            function.id, parent_environment
                        ))
                    })?;
                    Some(&raw_functions[parent_id])
                }
                None => None,
            };
            if !function.captures.is_empty() && parent.is_none() {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "capturing function {:?} has no lexical parent environment",
                    function.id
                )));
            }
            for capture in &function.captures {
                let owner_id = environments
                    .get(&capture.source_environment)
                    .ok_or_else(|| {
                        InterpreterError::InvalidMetadata(format!(
                            "capture {:?} refers to missing source environment {:?}",
                            capture.id, capture.source_environment
                        ))
                    })?;
                let owner = &raw_functions[owner_id];
                let source_binding = owner
                    .bindings
                    .iter()
                    .find(|binding| binding.id == capture.binding)
                    .ok_or_else(|| {
                        InterpreterError::InvalidMetadata(format!(
                            "capture {:?} refers to missing binding {:?}",
                            capture.id, capture.binding
                        ))
                    })?;
                let capture_mode_valid = match source_binding.kind.as_str() {
                    "var" | "let" | "parameter" => capture.mode == CaptureMode::Cell,
                    "const" => capture.mode == CaptureMode::Value,
                    "import" => capture.mode == CaptureMode::Cell,
                    _ => false,
                };
                if !capture_mode_valid {
                    return Err(InterpreterError::InvalidMetadata(format!(
                        "capture {:?} has a storage mode incompatible with source binding {:?}",
                        capture.id, capture.binding
                    )));
                }
                let parent = parent.ok_or_else(|| {
                    InterpreterError::InvalidMetadata("capture has no lexical parent".to_owned())
                })?;
                let direct = function.parent_environment.as_deref()
                    == Some(capture.source_environment.as_str())
                    && parent
                        .bindings
                        .iter()
                        .any(|binding| binding.id == capture.binding);
                let forwarded = parent.captures.iter().any(|item| {
                    item.source_environment == capture.source_environment
                        && item.binding == capture.binding
                });
                if !direct && !forwarded {
                    return Err(InterpreterError::InvalidMetadata(format!(
                        "capture {:?} is not visible from its immediate parent environment",
                        capture.id
                    )));
                }
            }
        }

        let mut binding_keys = BTreeSet::<(String, String)>::new();
        for function in raw_functions.values() {
            for binding in &function.bindings {
                binding_keys.insert((function.environment_id.clone(), binding.id.clone()));
            }
            for capture in &function.captures {
                binding_keys.insert((capture.source_environment.clone(), capture.binding.clone()));
                binding_keys.insert((closure_environment_key(&function.id), capture.id.clone()));
            }
        }
        let mut binding_ids = HashMap::<(String, String), BindingId>::new();
        for (index, key) in binding_keys.into_iter().enumerate() {
            let numeric =
                u32::try_from(index + 1).map_err(|_| InterpreterError::IdentitySpaceExceeded)?;
            binding_ids.insert(key, BindingId(numeric));
        }

        let mut forwarded_capture_bindings = HashMap::<(String, String, String), BindingId>::new();
        for function in raw_functions.values() {
            for capture in &function.captures {
                let alias_key = (closure_environment_key(&function.id), capture.id.clone());
                let alias = binding_ids
                    .get(&alias_key)
                    .copied()
                    .ok_or(InterpreterError::IdentitySpaceExceeded)?;
                forwarded_capture_bindings.insert(
                    (
                        function.environment_id.clone(),
                        capture.source_environment.clone(),
                        capture.binding.clone(),
                    ),
                    alias,
                );
            }
        }

        let function_count = u64::try_from(raw_functions.len())
            .map_err(|_| InterpreterError::IdentitySpaceExceeded)?;
        let first_function_id = NEXT_RUNTIME_FUNCTION_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                let next = current.checked_add(function_count)?;
                (next <= u64::from(u32::MAX) + 1).then_some(next)
            })
            .map_err(|_| InterpreterError::IdentitySpaceExceeded)?;

        let mut runtime_functions = HashMap::new();
        let mut functions = BTreeMap::new();
        for (index, (function_id, raw)) in raw_functions.into_iter().enumerate() {
            let offset =
                u64::try_from(index).map_err(|_| InterpreterError::IdentitySpaceExceeded)?;
            let numeric = u32::try_from(first_function_id + offset)
                .map_err(|_| InterpreterError::IdentitySpaceExceeded)?;
            let image = Rc::new(FunctionImage::build(
                raw,
                FunctionId(numeric),
                &binding_ids,
                &forwarded_capture_bindings,
            )?);
            runtime_functions.insert(numeric, function_id.clone());
            functions.insert(function_id, image);
        }

        for image in functions.values() {
            for instruction in &image.artifact.instructions {
                if let RegisterOperation::Constant {
                    constant,
                    kind: ConstantKind::FunctionId,
                    ..
                } = &instruction.operation
                {
                    let target = image
                        .artifact
                        .constants
                        .get(*constant as usize)
                        .and_then(JsonValue::as_str)
                        .ok_or(InterpreterError::InvalidConstant(*constant))?;
                    if !functions.contains_key(target) {
                        return Err(InterpreterError::MissingFunction(target.to_owned()));
                    }
                }
                if let RegisterOperation::Constant {
                    kind: ConstantKind::BigInt,
                    ..
                } = &instruction.operation
                {
                    return Err(InterpreterError::UnsupportedConstant(ConstantKind::BigInt));
                }
            }
        }

        Ok(Self {
            functions,
            runtime_functions,
            binding_ids,
        })
    }

    /// Loads and verifies one serialized function artifact.
    pub fn load_one(bytes: &[u8]) -> Result<Self, InterpreterError> {
        Self::load([bytes])
    }

    /// Returns the verified function count.
    #[must_use]
    pub fn function_count(&self) -> usize {
        self.functions.len()
    }

    /// Lists verified function identities and names in deterministic ID order.
    #[must_use]
    pub fn functions(&self) -> Vec<ExecutableFunctionInfo> {
        self.functions
            .values()
            .map(|image| ExecutableFunctionInfo {
                id: image.id.clone(),
                name: image.name.clone(),
            })
            .collect()
    }

    /// Returns manifest metadata for a function.
    #[must_use]
    pub fn function_metadata(&self, function_id: &str) -> Option<&JsonValue> {
        self.functions
            .get(function_id)
            .and_then(|image| image.artifact.manifest.get("metadata"))
    }

    /// Returns optional source/debug map for a function.
    #[must_use]
    pub fn source_map(&self, function_id: &str) -> Option<&JsonValue> {
        self.functions
            .get(function_id)
            .and_then(|image| image.artifact.source_map.as_ref())
    }

    /// Resolves a verified instruction offset to its source/debug metadata.
    #[must_use]
    pub fn source_location(
        &self,
        function_id: &str,
        byte_offset: u32,
    ) -> Option<InstructionLocation> {
        self.functions.get(function_id)?.location(byte_offset)
    }

    /// Executes an entry function and all nested VM calls.
    ///
    /// `entry_function_id` is the stable identity returned by `functions()`,
    /// not the human-readable source-level function name. Entry functions
    /// with lexical captures cannot be called directly.
    pub fn execute<H: Host>(
        &self,
        heap: &mut Heap,
        entry_function_id: &str,
        arguments: &[Value],
        host: &mut H,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, InterpreterError> {
        validate_options(&options)?;
        let mut state = ExecutionState::new(&options)?;
        let completion = self.execute_with_state(
            heap,
            entry_function_id,
            arguments,
            host,
            &options,
            &mut state,
            1,
            None,
        )?;
        Ok(state.report(completion))
    }

    /// Creates a debugger session bound to this module's verified source metadata.
    ///
    /// The returned session remains on the Runtime owner thread. Use its handle
    /// from a separate control thread to issue requests while execution is active.
    /// This API is compiled only in Debug and Development profiles.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn create_debugger_session(
        &self,
    ) -> Result<(DebuggerSession, DebuggerHandle), DebuggerError> {
        DebuggerSession::new(self)
    }

    /// Executes an entry function while servicing a production debugger session.
    ///
    /// Breakpoints, stepping and inspection are handled on the Runtime owner
    /// thread at VM dispatch safe points. This API is absent from Release builds.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn execute_debugged<H: Host>(
        &self,
        heap: &mut Heap,
        entry_function_id: &str,
        arguments: &[Value],
        host: &mut H,
        options: ExecutionOptions,
        debugger: &mut DebuggerSession,
    ) -> Result<ExecutionReport, InterpreterError> {
        validate_options(&options)?;
        let mut state = ExecutionState::new(&options)?;
        debugger
            .validate_module(self)
            .map_err(|error| InterpreterError::Debugger(error.to_string()))?;
        host.register_native_debug_functions(debugger)
            .map_err(InterpreterError::Debugger)?;
        debugger
            .activate()
            .map_err(|error| InterpreterError::Debugger(error.to_string()))?;
        let execution = self.execute_with_state(
            heap,
            entry_function_id,
            arguments,
            host,
            &options,
            &mut state,
            1,
            Some(&mut *debugger),
        );
        let cleanup = debugger.finish(heap);
        let completion = execution?;
        cleanup.map_err(|error| InterpreterError::Debugger(error.to_string()))?;
        Ok(state.report(completion))
    }

    /// Executes a callable Function value using this module's verified function table.
    ///
    /// Unlike execute(), this preserves the closure environment stored in the
    /// supplied Function value. It is used by the host-driven job pump to invoke
    /// queued callbacks without creating a second Runtime.
    pub fn execute_callable<H: Host>(
        &self,
        heap: &mut Heap,
        callee: Value,
        arguments: &[Value],
        host: &mut H,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, InterpreterError> {
        validate_options(&options)?;
        if let Some(token) = heap.host_function_token(callee)? {
            return Self::execute_registered_host_callable(
                heap, callee, token, arguments, host, options,
            );
        }
        let function_id = heap.function_id(callee)?;
        let entry_id = self.runtime_functions.get(&function_id.0).ok_or_else(|| {
            InterpreterError::MissingFunction(format!("runtime function {}", function_id.0))
        })?;
        let image = self
            .functions
            .get(entry_id)
            .cloned()
            .ok_or_else(|| InterpreterError::MissingFunction(entry_id.clone()))?;
        let depth_limit = options.max_call_depth.min(image.max_call_depth);
        let frame_stack_bytes = VmFrame::estimated_stack_bytes(&image);
        if frame_stack_bytes > options.max_stack_bytes {
            return Err(InterpreterError::StackQuotaExceeded {
                limit_bytes: options.max_stack_bytes,
                requested_bytes: frame_stack_bytes,
            });
        }

        let mut state = ExecutionState::new(&options)?;
        let scope = heap.open_scope()?;
        let setup = (|| {
            // Root inputs before activation allocations can collect.
            heap.scope_root(scope, callee)?;
            for argument in arguments {
                heap.scope_root(scope, *argument)?;
            }
            heap.scope_root(scope, options.global_this)?;
            heap.enter_function_call(
                callee,
                &image.definition,
                Value::undefined(),
                arguments,
                options.global_this,
            )
        })();
        let activation = match setup {
            Ok(activation) => activation,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(error.into());
            }
        };
        if let Err(error) = heap.close_scope(scope) {
            let _ = heap.leave_function_call(activation);
            return Err(error.into());
        }

        let root_frame =
            match VmFrame::new(heap, image, activation, callee, arguments, 1, depth_limit) {
                Ok(frame) => frame,
                Err(error) => {
                    let _ = heap.leave_function_call(activation);
                    return Err(error);
                }
            };
        state.max_call_depth_reached = 1;
        state.active_stack_bytes = frame_stack_bytes;
        state.max_stack_bytes_reached = frame_stack_bytes;
        let completion = self.run_loop(heap, host, &options, &mut state, None, vec![root_frame]);
        state.active_stack_bytes = 0;
        completion.map(|completion| state.report(completion))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_callable_with_state<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        callee: Value,
        this_value: Value,
        arguments: &[Value],
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        entry_depth: u32,
        mut debugger: Option<&mut DebuggerSession>,
    ) -> Result<ExecutionCompletion, InterpreterError> {
        if entry_depth > options.max_call_depth {
            return Err(InterpreterError::CallDepthExceeded {
                limit: options.max_call_depth,
            });
        }
        if let Some(token) = heap.host_function_token(callee)? {
            let scope = heap.open_scope()?;
            let setup = (|| {
                heap.scope_root(scope, callee)?;
                heap.scope_root(scope, this_value)?;
                for argument in arguments {
                    heap.scope_root(scope, *argument)?;
                }
                Ok::<(), HeapError>(())
            })();
            if let Err(error) = setup {
                let _ = heap.close_scope(scope);
                return Err(error.into());
            }
            if let Some(reason) = state.poll(true) {
                heap.close_scope(scope)?;
                return Ok(ExecutionCompletion::Interrupted(reason));
            }
            let (function_id, function_name) = host
                .registered_function_frame_info(token)
                .unwrap_or_else(|| {
                    (
                        "registered-host-function".to_owned(),
                        "registered host function".to_owned(),
                    )
                });
            let callback_location = state.last_location();
            let trace_token =
                match state.push_host_callback_frame(function_id, function_name, callback_location)
                {
                    Ok(token) => token,
                    Err(error) => {
                        let cleanup = heap.close_scope(scope);
                        return match cleanup {
                            Ok(()) => Err(error),
                            Err(cleanup) => Err(InterpreterError::Runtime(cleanup)),
                        };
                    }
                };
            let reentrant_allowed = host.registered_function_may_reenter(token);
            let reentrant_host = reentrant_allowed
                .then(|| host.clone_for_reentrant_execution())
                .flatten();
            let call_site_location = state.last_location();
            let mut call_context = HostCallContext {
                heap,
                state,
                debugger: debugger.as_deref_mut(),
                options,
                parent_depth: entry_depth,
                this_value,
                module: Some(self),
                reentrant_host,
                reentrant_allowed,
                call_site: None,
                call_site_location,
                call_site_cache: OnceCell::new(),
            };
            let execution =
                match host.call_registered_with_context(&mut call_context, token, arguments) {
                    Ok(HostCallCompletion::Normal(value)) => call_context
                        .heap
                        .scope_root(scope, value)
                        .map(|()| {
                            call_context.state.clear_exception_stack();
                            ExecutionCompletion::Return(value)
                        })
                        .map_err(InterpreterError::Runtime),
                    Ok(HostCallCompletion::Throw(value)) | Err(HostError::Throw(value)) => {
                        call_context
                            .heap
                            .scope_root(scope, value)
                            .map(|()| {
                                call_context.state.capture_exception_stack();
                                ExecutionCompletion::Throw(value)
                            })
                            .map_err(InterpreterError::Runtime)
                    }
                    Ok(HostCallCompletion::Interrupted(reason)) => {
                        call_context.state.clear_exception_stack();
                        Ok(ExecutionCompletion::Interrupted(reason))
                    }
                    Err(HostError::Denied) => Err(InterpreterError::HostCapabilityDenied(
                        "registered host function".to_owned(),
                    )),
                    Err(HostError::WrongRuntime) => Err(InterpreterError::HostRuntimeMismatch),
                    Err(HostError::Runtime(error)) => Err(InterpreterError::Runtime(error)),
                    Err(HostError::Panicked) => Err(InterpreterError::HostCallbackPanicked),
                    Err(HostError::CallbackFailed) => Err(InterpreterError::HostCallbackFailed),
                    Err(HostError::InvalidCompletion) => {
                        Err(InterpreterError::InvalidHostCompletion)
                    }
                };
            let pop = call_context.state.pop_frame(trace_token);
            drop(call_context);
            let cleanup = heap.close_scope(scope);
            let completion = match (pop, execution, cleanup) {
                (Err(error), _, _) => Err(error),
                (_, Err(error), _) => Err(error),
                (_, _, Err(error)) => Err(InterpreterError::Runtime(error)),
                (Ok(()), Ok(completion), Ok(())) => Ok(completion),
            }?;
            if !matches!(completion, ExecutionCompletion::Interrupted(_))
                && let Some(reason) = state.poll(true)
            {
                state.clear_exception_stack();
                return Ok(ExecutionCompletion::Interrupted(reason));
            }
            return Ok(completion);
        }

        let function_id = heap.function_id(callee)?;
        let entry_id = self.runtime_functions.get(&function_id.0).ok_or_else(|| {
            InterpreterError::MissingFunction(format!("runtime function {}", function_id.0))
        })?;
        let image = self
            .functions
            .get(entry_id)
            .cloned()
            .ok_or_else(|| InterpreterError::MissingFunction(entry_id.clone()))?;
        let depth_limit = options.max_call_depth.min(image.max_call_depth);
        if entry_depth > depth_limit {
            return Err(InterpreterError::CallDepthExceeded { limit: depth_limit });
        }
        let base_stack_bytes = state.active_stack_bytes;
        let frame_stack_bytes = VmFrame::estimated_stack_bytes(&image);
        let requested_stack_bytes = base_stack_bytes.saturating_add(frame_stack_bytes);
        if requested_stack_bytes > options.max_stack_bytes {
            return Err(InterpreterError::StackQuotaExceeded {
                limit_bytes: options.max_stack_bytes,
                requested_bytes: requested_stack_bytes,
            });
        }

        let scope = heap.open_scope()?;
        let setup = (|| {
            heap.scope_root(scope, callee)?;
            heap.scope_root(scope, this_value)?;
            for argument in arguments {
                heap.scope_root(scope, *argument)?;
            }
            heap.scope_root(scope, options.global_this)?;
            heap.enter_function_call(
                callee,
                &image.definition,
                this_value,
                arguments,
                options.global_this,
            )
        })();
        let activation = match setup {
            Ok(activation) => activation,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(error.into());
            }
        };
        if let Err(error) = heap.close_scope(scope) {
            let _ = heap.leave_function_call(activation);
            return Err(error.into());
        }
        let root_frame = match VmFrame::new(
            heap,
            image,
            activation,
            callee,
            arguments,
            entry_depth,
            depth_limit,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = heap.leave_function_call(activation);
                return Err(error);
            }
        };
        state.max_call_depth_reached = state.max_call_depth_reached.max(entry_depth);
        state.active_stack_bytes = requested_stack_bytes;
        state.max_stack_bytes_reached = state.max_stack_bytes_reached.max(requested_stack_bytes);
        let completion = self.run_loop(heap, host, options, state, debugger, vec![root_frame]);
        state.active_stack_bytes = base_stack_bytes;
        completion
    }

    fn execute_registered_host_callable<H: Host>(
        heap: &mut Heap,
        callee: Value,
        token: HostFunctionToken,
        arguments: &[Value],
        host: &mut H,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, InterpreterError> {
        validate_options(&options)?;
        let mut state = ExecutionState::new(&options)?;
        let scope = heap.open_scope()?;
        let setup = (|| {
            heap.scope_root(scope, callee)?;
            for argument in arguments {
                heap.scope_root(scope, *argument)?;
            }
            heap.scope_root(scope, options.global_this)?;
            Ok::<(), HeapError>(())
        })();
        if let Err(error) = setup {
            let _ = heap.close_scope(scope);
            return Err(InterpreterError::Runtime(error));
        }

        state.max_call_depth_reached = 1;
        let execution = if let Some(reason) = state.poll(true) {
            Ok(ExecutionCompletion::Interrupted(reason))
        } else {
            let mut call_context = HostCallContext {
                heap,
                state: &mut state,
                debugger: None,
                options: &options,
                parent_depth: 1,
                this_value: Value::undefined(),
                module: None,
                reentrant_host: None,
                reentrant_allowed: false,
                call_site: None,
                call_site_location: None,
                call_site_cache: OnceCell::new(),
            };
            match host.call_registered_with_context(&mut call_context, token, arguments) {
                Ok(HostCallCompletion::Normal(value)) => {
                    call_context.heap.scope_root(scope, value)?;
                    Ok(ExecutionCompletion::Return(value))
                }
                Ok(HostCallCompletion::Throw(value)) | Err(HostError::Throw(value)) => {
                    call_context.heap.scope_root(scope, value)?;
                    Ok(ExecutionCompletion::Throw(value))
                }
                Ok(HostCallCompletion::Interrupted(reason)) => {
                    Ok(ExecutionCompletion::Interrupted(reason))
                }
                Err(HostError::Denied) => Err(InterpreterError::HostCapabilityDenied(
                    "registered host function".to_owned(),
                )),
                Err(HostError::WrongRuntime) => Err(InterpreterError::HostRuntimeMismatch),
                Err(HostError::Runtime(error)) => Err(InterpreterError::Runtime(error)),
                Err(HostError::Panicked) => Err(InterpreterError::HostCallbackPanicked),
                Err(HostError::CallbackFailed) => Err(InterpreterError::HostCallbackFailed),
                Err(HostError::InvalidCompletion) => Err(InterpreterError::InvalidHostCompletion),
            }
        };
        let cleanup = heap.close_scope(scope);
        let completion = match (execution, cleanup) {
            (Ok(completion), Ok(())) => completion,
            (Err(error), _) => return Err(error),
            (Ok(_), Err(error)) => return Err(InterpreterError::Runtime(error)),
        };
        Ok(state.report(completion))
    }

    /// Instantiates a module Program closure and its persistent lexical environment.
    ///
    /// All top-level bindings are created uninitialized (except explicit
    /// variable initializers). The host must link import aliases before
    /// calling execute_in_environment().
    pub fn instantiate_module_entry(
        &self,
        heap: &mut Heap,
        entry_function_id: &str,
    ) -> Result<(Value, LexicalEnvironment), InterpreterError> {
        let image = self
            .functions
            .get(entry_function_id)
            .ok_or_else(|| InterpreterError::MissingFunction(entry_function_id.to_owned()))?;
        if !image.captures.is_empty() || !image.definition.parameters.is_empty() {
            return Err(InterpreterError::InvalidMetadata(
                "module entry function cannot have parameters or lexical captures".to_owned(),
            ));
        }
        let scope = heap.open_scope()?;
        let environment = match heap.create_environment(None, &image.definition.locals) {
            Ok(environment) => environment,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(InterpreterError::InvalidMetadata(format!(
                    "module environment instantiation failed: {error:?}; local bindings: {:?}",
                    image
                        .definition
                        .locals
                        .iter()
                        .map(|binding| binding.id.0)
                        .collect::<Vec<_>>()
                )));
            }
        };
        heap.scope_root_environment(scope, environment)?;
        let closure = match heap.create_module_closure(&image.definition, environment) {
            Ok(closure) => closure,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(InterpreterError::InvalidMetadata(format!(
                    "module Program closure creation failed: {error:?}; function ID: {:?}; locals: {:?}; captures: {:?}",
                    image.definition.id,
                    image
                        .definition
                        .locals
                        .iter()
                        .map(|binding| binding.id.0)
                        .collect::<Vec<_>>(),
                    image.definition.captures
                )));
            }
        };
        heap.scope_root(scope, closure)?;
        heap.close_scope(scope)?;
        Ok((closure, environment))
    }

    /// Reads one module lexical binding by its canonical environment and binding IDs.
    pub fn read_module_binding(
        &self,
        heap: &Heap,
        environment_id: &str,
        binding_id: &str,
        environment: LexicalEnvironment,
    ) -> Result<Value, InterpreterError> {
        let binding = self
            .binding_ids
            .get(&(environment_id.to_owned(), binding_id.to_owned()))
            .copied()
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "missing module binding {environment_id:?}/{binding_id:?}"
                ))
            })?;
        Ok(heap.load_binding(environment, binding)?)
    }

    /// Links an import slot to the exporter slot using a read-only live alias.
    pub fn link_import_binding(
        &self,
        heap: &mut Heap,
        link: ModuleBindingLink<'_>,
    ) -> Result<(), InterpreterError> {
        let importer = self
            .binding_ids
            .get(&(
                link.importer_environment_id.to_owned(),
                link.importer_binding_id.to_owned(),
            ))
            .copied()
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "missing importer binding {:?}/{:?}",
                    link.importer_environment_id, link.importer_binding_id
                ))
            })?;
        let exporter = self
            .binding_ids
            .get(&(
                link.exporter_environment_id.to_owned(),
                link.exporter_binding_id.to_owned(),
            ))
            .copied()
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "missing exporter binding {:?}/{:?}",
                    link.exporter_environment_id, link.exporter_binding_id
                ))
            })?;
        heap.link_binding_alias(
            link.importer_environment,
            importer,
            link.exporter_environment,
            exporter,
        )
        .map_err(|error| {
            InterpreterError::InvalidMetadata(format!(
                "module import alias linking failed: {error:?}"
            ))
        })?;
        Ok(())
    }

    /// Evaluates a module Program in its pre-instantiated module environment.
    pub fn execute_in_environment<H: Host>(
        &self,
        heap: &mut Heap,
        entry_function_id: &str,
        callee: Value,
        environment: LexicalEnvironment,
        host: &mut H,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, InterpreterError> {
        validate_options(&options)?;
        let image = self
            .functions
            .get(entry_function_id)
            .cloned()
            .ok_or_else(|| InterpreterError::MissingFunction(entry_function_id.to_owned()))?;
        let function_id = heap.function_id(callee)?;
        if self
            .runtime_functions
            .get(&function_id.0)
            .map(String::as_str)
            != Some(entry_function_id)
        {
            return Err(InterpreterError::InvalidMetadata(
                "module entry closure does not match the selected Program function".to_owned(),
            ));
        }
        let depth_limit = options.max_call_depth.min(image.max_call_depth);
        let frame_stack_bytes = VmFrame::estimated_stack_bytes(&image);
        if frame_stack_bytes > options.max_stack_bytes {
            return Err(InterpreterError::StackQuotaExceeded {
                limit_bytes: options.max_stack_bytes,
                requested_bytes: frame_stack_bytes,
            });
        }

        if !image.definition.parameters.is_empty() {
            return Err(InterpreterError::InvalidMetadata(format!(
                "module Program function unexpectedly declares {} parameters",
                image.definition.parameters.len()
            )));
        }
        if !heap.closure_matches_environment(callee, image.definition.id, environment)? {
            return Err(InterpreterError::InvalidMetadata(
                "module Program closure is not bound to its instantiated lexical environment"
                    .to_owned(),
            ));
        }
        let mut state = ExecutionState::new(&options)?;
        let scope = heap.open_scope()?;
        let setup = (|| {
            heap.scope_root(scope, callee)?;
            heap.scope_root(scope, options.global_this)?;
            heap.enter_function_call_in_environment(
                callee,
                &image.definition,
                environment,
                Value::undefined(),
                options.global_this,
            )
        })();
        let activation = match setup {
            Ok(activation) => activation,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(InterpreterError::InvalidMetadata(format!(
                    "module Program activation failed: {error:?}"
                )));
            }
        };
        if let Err(error) = heap.close_scope(scope) {
            let _ = heap.leave_function_call(activation);
            return Err(error.into());
        }
        let root_frame = match VmFrame::new(heap, image, activation, callee, &[], 1, depth_limit) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = heap.leave_function_call(activation);
                return Err(InterpreterError::InvalidMetadata(format!(
                    "module Program VM frame creation failed: {error:?}"
                )));
            }
        };
        state.max_call_depth_reached = 1;
        state.active_stack_bytes = frame_stack_bytes;
        state.max_stack_bytes_reached = frame_stack_bytes;
        let completion = self.run_loop(heap, host, &options, &mut state, None, vec![root_frame]);
        state.active_stack_bytes = 0;
        completion.map(|completion| state.report(completion))
    }

    /// Returns whether a Function value belongs to this verified module.
    pub fn contains_callable(&self, heap: &Heap, callee: Value) -> Result<bool, InterpreterError> {
        let function_id = heap.function_id(callee)?;
        Ok(self.runtime_functions.contains_key(&function_id.0))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_with_state<H: Host>(
        &self,
        heap: &mut Heap,
        entry_function: &str,
        arguments: &[Value],
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        entry_depth: u32,
        debugger: Option<&mut DebuggerSession>,
    ) -> Result<ExecutionCompletion, InterpreterError> {
        let image = self
            .functions
            .get(entry_function)
            .cloned()
            .ok_or_else(|| InterpreterError::MissingFunction(entry_function.to_owned()))?;
        if !image.captures.is_empty() {
            return Err(InterpreterError::InvalidMetadata(format!(
                "entry function {entry_function:?} requires lexical captures"
            )));
        }
        let depth_limit = options.max_call_depth.min(image.max_call_depth);
        if entry_depth > depth_limit {
            return Err(InterpreterError::CallDepthExceeded { limit: depth_limit });
        }
        let base_stack_bytes = state.active_stack_bytes;
        let frame_stack_bytes = VmFrame::estimated_stack_bytes(&image);
        let requested_stack_bytes = base_stack_bytes.saturating_add(frame_stack_bytes);
        if requested_stack_bytes > options.max_stack_bytes {
            return Err(InterpreterError::StackQuotaExceeded {
                limit_bytes: options.max_stack_bytes,
                requested_bytes: requested_stack_bytes,
            });
        }

        let scope = heap.open_scope()?;
        let setup = (|| {
            // The host may pass freshly allocated, non-persistent Values.
            // Root them before creating the entry environment/closure, because
            // those Runtime allocations may trigger collection under quota
            // pressure before enter_function_call has installed activation roots.
            for argument in arguments {
                heap.scope_root(scope, *argument)?;
            }
            heap.scope_root(scope, options.global_this)?;
            let outer = heap.create_environment(None, &[])?;
            heap.scope_root_environment(scope, outer)?;
            let closure =
                heap.create_execution_entry_closure(&image.definition, outer, options.global_this)?;
            heap.scope_root(scope, closure)?;
            let activation = heap.enter_function_call(
                closure,
                &image.definition,
                Value::undefined(),
                arguments,
                options.global_this,
            )?;
            Ok::<_, HeapError>((activation, closure))
        })();
        let (activation, function_value) = match setup {
            Ok(activation) => activation,
            Err(error) => {
                let _ = heap.close_scope(scope);
                return Err(error.into());
            }
        };
        if let Err(error) = heap.close_scope(scope) {
            let _ = heap.leave_function_call(activation);
            return Err(error.into());
        }

        let root_frame = match VmFrame::new(
            heap,
            image,
            activation,
            function_value,
            arguments,
            entry_depth,
            depth_limit,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = heap.leave_function_call(activation);
                return Err(error);
            }
        };
        state.max_call_depth_reached = state.max_call_depth_reached.max(entry_depth);
        state.active_stack_bytes = requested_stack_bytes;
        state.max_stack_bytes_reached = state.max_stack_bytes_reached.max(requested_stack_bytes);
        let completion = self.run_loop(heap, host, options, state, debugger, vec![root_frame]);
        state.active_stack_bytes = base_stack_bytes;
        completion
    }

    /// Executes without granting host capabilities.
    pub fn execute_without_host(
        &self,
        heap: &mut Heap,
        entry_function: &str,
        arguments: &[Value],
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, InterpreterError> {
        self.execute(heap, entry_function, arguments, &mut NoHost, options)
    }

    fn run_loop<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        mut debugger: Option<&mut DebuggerSession>,
        mut frames: Vec<VmFrame>,
    ) -> Result<ExecutionCompletion, InterpreterError> {
        let trace_base = state.call_stack.len();
        if state.call_stack.try_reserve(frames.len()).is_err() {
            let cleanup = self.unwind_frames(heap, &mut frames, debugger.as_deref_mut());
            cleanup?;
            return Err(InterpreterError::Runtime(HeapError::AllocationFailed));
        }
        for frame in &frames {
            if let Err(error) = state
                .push_frame(ExecutionFrameSnapshot {
                    kind: ExecutionFrameKind::Interpreter,
                    function_id: frame.image.id.clone(),
                    function_name: frame.image.name.clone(),
                    closure_context: Some(frame.image.environment_id.clone()),
                    location: None,
                })
                .and_then(|_| state.bind_vm_frame_id(frame.debugger_frame_id()))
            {
                state.truncate_frames(trace_base);
                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                return Err(error);
            }
        }
        let result = self.run_loop_inner(heap, host, options, state, debugger, frames);
        state.truncate_frames(trace_base);
        result
    }

    fn run_loop_inner<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        debugger: Option<&mut DebuggerSession>,
        mut frames: Vec<VmFrame>,
    ) -> Result<ExecutionCompletion, InterpreterError> {
        let mut debugger = debugger;

        loop {
            let Some(mut frame) = frames.pop() else {
                return Err(InterpreterError::InvalidControlFlow(0));
            };
            if frame.entry_poll {
                if let Some(reason) = state.poll(true) {
                    frames.push(frame);
                    self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                    return Ok(ExecutionCompletion::Interrupted(reason));
                }
                frame.entry_poll = false;
            }
            if state.fuel_remaining == 0 {
                frames.push(frame);
                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                return Ok(ExecutionCompletion::Interrupted(
                    ExecutionInterruption::FuelExhausted,
                ));
            }

            let instruction = match frame.image.artifact.instructions.get(frame.pc).cloned() {
                Some(instruction) => instruction,
                None => {
                    let offset = frame.image.artifact.code.len() as u32;
                    frames.push(frame);
                    self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                    return Err(InterpreterError::InvalidControlFlow(offset));
                }
            };
            state.last_location = Some((Rc::clone(&frame.image), instruction.offset));
            state.update_interpreter_location(&frame.image, instruction.offset);
            let force_poll = operation_needs_interrupt(&instruction.operation)
                || state.instructions_executed == 0
                || state
                    .instructions_executed
                    .is_multiple_of(u64::from(options.interrupt_poll_interval));
            if let Some(reason) = state.poll(force_poll) {
                frames.push(frame);
                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                return Ok(ExecutionCompletion::Interrupted(reason));
            }

            state.fuel_remaining -= 1;
            state.instructions_executed = state.instructions_executed.saturating_add(1);
            let scope = frame.root_scope;
            if let Err(error) = heap.scope_clear(scope) {
                frames.push(frame);
                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                return Err(error.into());
            }
            #[cfg(any(debug_assertions, feature = "debugger"))]
            {
                frame.last_offset = Some(instruction.offset);
                if let Some(session) = debugger.as_deref_mut() {
                    let last_location = state.last_location();
                    if let Err(error) = session.before_instruction(
                        heap,
                        state,
                        &frames,
                        &frame,
                        last_location.as_ref(),
                    ) {
                        frames.push(frame);
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Err(InterpreterError::Debugger(error.to_string()));
                    }
                }
            }

            let step = self.dispatch(
                heap,
                host,
                options,
                state,
                &mut frame,
                scope,
                &instruction,
                debugger.as_deref_mut(),
            );

            #[cfg(any(debug_assertions, feature = "debugger"))]
            if let Ok(Step::Complete(ExecutionCompletion::Throw(value))) = &step
                && let Some(session) = debugger.as_deref_mut()
            {
                let last_location = state.last_location();
                if let Err(error) = session.on_exception(
                    heap,
                    state,
                    &frames,
                    &frame,
                    last_location.as_ref(),
                    *value,
                ) {
                    frames.push(frame);
                    self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                    return Err(InterpreterError::Debugger(error.to_string()));
                }
            }
            match step {
                Ok(Step::Continue { next_pc, back_edge }) => {
                    frame.pc = next_pc;
                    // Runtime helpers and host callbacks are cooperative
                    // interrupt boundaries on both entry and return. Polling
                    // only before a callback can miss cancellation requested
                    // while the callback was running, especially when the
                    // ordinary dispatch interval is greater than one.
                    if (back_edge || operation_needs_interrupt(&instruction.operation))
                        && let Some(reason) = state.poll(true)
                    {
                        frames.push(frame);
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Ok(ExecutionCompletion::Interrupted(reason));
                    }
                    frames.push(frame);
                }
                Ok(Step::PushFrame {
                    child,
                    pending_kind,
                    destination,
                }) => {
                    frame.pc += 1;
                    frame.pending_call = Some(PendingCall {
                        destination,
                        kind: pending_kind,
                    });
                    state.max_call_depth_reached = state.max_call_depth_reached.max(child.depth);
                    let requested_stack_bytes =
                        state.active_stack_bytes.saturating_add(child.stack_bytes);
                    if requested_stack_bytes > options.max_stack_bytes {
                        heap.close_scope(child.root_scope)?;
                        heap.leave_function_call(child.activation)?;
                        frames.push(frame);
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Err(InterpreterError::StackQuotaExceeded {
                            limit_bytes: options.max_stack_bytes,
                            requested_bytes: requested_stack_bytes,
                        });
                    }
                    state.active_stack_bytes = requested_stack_bytes;
                    state.max_stack_bytes_reached =
                        state.max_stack_bytes_reached.max(requested_stack_bytes);
                    let child = *child;
                    if let Err(error) = state
                        .push_frame(ExecutionFrameSnapshot {
                            kind: ExecutionFrameKind::Interpreter,
                            function_id: child.image.id.clone(),
                            function_name: child.image.name.clone(),
                            closure_context: Some(child.image.environment_id.clone()),
                            location: None,
                        })
                        .and_then(|_| state.bind_vm_frame_id(child.debugger_frame_id()))
                    {
                        let mut cleanup_error = heap
                            .close_scope(child.root_scope)
                            .err()
                            .map(InterpreterError::Runtime);
                        if let Err(cleanup) = heap.leave_function_call(child.activation) {
                            cleanup_error.get_or_insert(InterpreterError::Runtime(cleanup));
                        }
                        frames.push(frame);
                        if let Err(cleanup) =
                            self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())
                        {
                            cleanup_error.get_or_insert(cleanup);
                        }
                        return Err(cleanup_error.unwrap_or(error));
                    }
                    frames.push(frame);
                    frames.push(child);
                }
                Ok(Step::Complete(completion)) => {
                    if matches!(completion, ExecutionCompletion::Throw(_)) {
                        state.capture_exception_stack();
                    }
                    // Function exit is the return side of a call boundary.
                    // Observe cancellation/deadline before releasing the
                    // child's roots and publishing its completion to the
                    // caller. An already-produced interruption is preserved.
                    if !matches!(completion, ExecutionCompletion::Interrupted(_))
                        && let Some(reason) = state.poll(true)
                    {
                        frames.push(frame);
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Ok(ExecutionCompletion::Interrupted(reason));
                    }
                    if let Err(error) = heap.close_scope(frame.root_scope) {
                        frames.push(frame);
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Err(error.into());
                    }
                    if let Err(error) = heap.leave_function_call(frame.activation) {
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Err(error.into());
                    }
                    #[cfg(any(debug_assertions, feature = "debugger"))]
                    if let Some(session) = debugger.as_deref_mut() {
                        session.frame_exited(frame.id);
                    }
                    state.active_stack_bytes =
                        state.active_stack_bytes.saturating_sub(frame.stack_bytes);
                    if state.call_stack.last().is_some_and(|entry| {
                        entry.snapshot.kind == ExecutionFrameKind::Interpreter
                            && entry.snapshot.function_id == frame.image.id
                    }) {
                        state.call_stack.pop();
                    } else {
                        self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                        return Err(InterpreterError::InvalidExecutionFrame);
                    }
                    match completion {
                        ExecutionCompletion::Return(value) => {
                            let Some(mut caller) = frames.pop() else {
                                return Ok(ExecutionCompletion::Return(value));
                            };
                            let Some(pending) = caller.pending_call.take() else {
                                frames.push(caller);
                                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                                return Err(InterpreterError::InvalidControlFlow(
                                    instruction.offset,
                                ));
                            };
                            let result = match pending.kind {
                                PendingKind::Call => value,
                                PendingKind::Construct(instance) => {
                                    if matches!(
                                        value.value_type(),
                                        ValueType::Object | ValueType::Function
                                    ) {
                                        value
                                    } else {
                                        instance
                                    }
                                }
                            };
                            if let Err(error) = write_register(
                                heap,
                                &mut caller,
                                pending.destination,
                                RegisterValue::Value(result),
                            ) {
                                frames.push(caller);
                                self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                                return Err(error);
                            }
                            frames.push(caller);
                        }
                        ExecutionCompletion::Throw(value) => {
                            self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                            return Ok(ExecutionCompletion::Throw(value));
                        }
                        ExecutionCompletion::Interrupted(reason) => {
                            self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                            return Ok(ExecutionCompletion::Interrupted(reason));
                        }
                    }
                }
                Err(error) => {
                    frames.push(frame);
                    self.unwind_frames(heap, &mut frames, debugger.as_deref_mut())?;
                    return Err(error);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        frame: &mut VmFrame,
        scope: ScopeToken,
        instruction: &DecodedRegisterInstruction,
        debugger: Option<&mut DebuggerSession>,
    ) -> Result<Step, InterpreterError> {
        let next_pc = frame.pc + 1;
        match &instruction.operation {
            RegisterOperation::Constant {
                destination,
                constant,
                kind,
            } => {
                let value = materialize_constant(heap, &frame.image.artifact, *constant, *kind)?;
                write_register(heap, frame, *destination, value)?;
                Ok(Step::Continue {
                    next_pc,
                    back_edge: false,
                })
            }
            RegisterOperation::Unary {
                destination,
                source,
                operation,
            } => {
                let source_value = read_register(frame, *source)?.clone();
                let result = match operation {
                    UnaryOperation::Copy => source_value,
                    UnaryOperation::ToBoolean => RegisterValue::Value(Value::boolean(
                        heap.to_boolean(read_value_slot(&source_value)?)?,
                    )),
                    UnaryOperation::ToNumber => RegisterValue::Value(Value::number(
                        heap.to_number(read_value_slot(&source_value)?)?,
                    )),
                    UnaryOperation::ToString => {
                        RegisterValue::Value(to_js_string(heap, read_value_slot(&source_value)?)?)
                    }
                    UnaryOperation::IsNullish => RegisterValue::Value(Value::boolean(matches!(
                        read_value_slot(&source_value)?.value_type(),
                        ValueType::Null | ValueType::Undefined
                    ))),
                    UnaryOperation::TypeOf => {
                        let value = read_value_slot(&source_value)?;
                        let text = match value.value_type() {
                            ValueType::Undefined => "undefined",
                            ValueType::Null | ValueType::Object => "object",
                            ValueType::Boolean => "boolean",
                            ValueType::Number => "number",
                            ValueType::String => "string",
                            ValueType::Function => "function",
                        };
                        RegisterValue::Value(heap.allocate_string(text)?)
                    }
                    UnaryOperation::LoadBinding => match source_value {
                        RegisterValue::Uninitialized => {
                            return Err(InterpreterError::Runtime(HeapError::UninitializedBinding));
                        }
                        RegisterValue::Value(value) => RegisterValue::Value(value),
                        RegisterValue::Cell(_) | RegisterValue::Token { .. } => {
                            return Err(InterpreterError::InvalidRegister(*source));
                        }
                    },
                };
                if *operation == UnaryOperation::Copy
                    && let Some(binding) = frame.image.register_bindings.get(destination)
                    && frame.image.const_binding_ids.contains(binding)
                    && !frame.initialized_bindings.contains(binding)
                {
                    // A non-captured const declared in a loop-reentered block
                    // shares this function activation's flattened environment
                    // in Core IR v1. Its value lives in the SSA register, which
                    // is overwritten on each iteration; only the first value
                    // must be installed in the environment for ordinary
                    // lexical/capture bookkeeping. The compiler rejects
                    // captured consts from re-entered blocks until per-iteration
                    // lexical environments are available.
                    let value = read_value_slot(&result)?;
                    heap.initialize_binding(frame.activation.environment(), *binding, value)?;
                    frame.initialized_bindings.insert(*binding);
                }
                write_register(heap, frame, *destination, result)?;
                Ok(Step::Continue {
                    next_pc,
                    back_edge: false,
                })
            }
            RegisterOperation::Binary {
                destination,
                left,
                right,
                operation,
            } => {
                let left = read_value(frame, *left)?;
                let right = read_value(frame, *right)?;
                let result = match operation {
                    BinaryOperation::Add => RegisterValue::Value(js_add(heap, left, right)?),
                    BinaryOperation::Subtract => RegisterValue::Value(Value::number(
                        heap.to_number(left)? - heap.to_number(right)?,
                    )),
                    BinaryOperation::Multiply => RegisterValue::Value(Value::number(
                        heap.to_number(left)? * heap.to_number(right)?,
                    )),
                    BinaryOperation::StrictEqual => {
                        RegisterValue::Value(Value::boolean(heap.strict_equal(left, right)?))
                    }
                    BinaryOperation::LessThan => RegisterValue::Value(Value::boolean(
                        abstract_relational_compare(heap, left, right, false)?,
                    )),
                    BinaryOperation::GreaterThan => RegisterValue::Value(Value::boolean(
                        abstract_relational_compare(heap, left, right, true)?,
                    )),
                    BinaryOperation::LessThanOrEqual => RegisterValue::Value(Value::boolean(
                        abstract_relational_compare_inclusive(heap, left, right, false, true)?,
                    )),
                    BinaryOperation::GreaterThanOrEqual => RegisterValue::Value(Value::boolean(
                        abstract_relational_compare_inclusive(heap, left, right, true, true)?,
                    )),
                };
                write_register(heap, frame, *destination, result)?;
                Ok(Step::Continue {
                    next_pc,
                    back_edge: false,
                })
            }
            RegisterOperation::Call {
                destination,
                kind,
                sources,
            } => self.dispatch_call(
                heap,
                host,
                options,
                state,
                frame,
                scope,
                *destination,
                *kind,
                sources,
                instruction.offset,
                debugger,
            ),
            RegisterOperation::Jump { target } => {
                let target_pc = frame
                    .image
                    .offset_to_index
                    .get(target)
                    .copied()
                    .ok_or(InterpreterError::InvalidControlFlow(*target))?;
                Ok(Step::Continue {
                    next_pc: target_pc,
                    back_edge: *target <= instruction.offset,
                })
            }
            RegisterOperation::Branch {
                condition,
                then_target,
                else_target,
            } => {
                let condition = read_value(frame, *condition)?;
                let target = if heap.to_boolean(condition)? {
                    *then_target
                } else {
                    *else_target
                };
                let target_pc = frame
                    .image
                    .offset_to_index
                    .get(&target)
                    .copied()
                    .ok_or(InterpreterError::InvalidControlFlow(target))?;
                Ok(Step::Continue {
                    next_pc: target_pc,
                    back_edge: target <= instruction.offset,
                })
            }
            RegisterOperation::Return { source } => Ok(Step::Complete(
                ExecutionCompletion::Return(read_value(frame, *source)?),
            )),
            RegisterOperation::Throw { source } => Ok(Step::Complete(ExecutionCompletion::Throw(
                read_value(frame, *source)?,
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_call<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        frame: &mut VmFrame,
        scope: ScopeToken,
        destination: u16,
        kind: CallKind,
        sources: &[u16],
        offset: u32,
        mut debugger: Option<&mut DebuggerSession>,
    ) -> Result<Step, InterpreterError> {
        #[cfg(any(debug_assertions, feature = "debugger"))]
        if debugger.is_some() {
            state.capture_interpreter_frame(frame)?;
        }
        match kind {
            CallKind::GlobalThis => {
                let value = options.global_this;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::ObjectCreate => {
                let value = heap.allocate_object()?;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::ArrayCreate => {
                let value = heap.allocate_array()?;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::IterableSnapshot => {
                let iterable = read_value(frame, sources[0])?;
                heap.scope_root(scope, iterable)?;
                let values_key = heap.intern_property_key("__ogma_set_values")?;
                let values = heap.get_property(iterable, values_key)?;
                let source = if values.is_undefined() {
                    iterable
                } else {
                    values
                };
                heap.scope_root(scope, source)?;
                let length = heap.array_length(source)?;
                let snapshot = heap.allocate_array()?;
                heap.scope_root(scope, snapshot)?;
                for index in 0..length {
                    let key = heap.intern_property_key(&index.to_string())?;
                    let value = heap.get_property(source, key)?;
                    heap.set_property_or_throw(snapshot, key, value)?;
                }
                write_register(heap, frame, destination, RegisterValue::Value(snapshot))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::ObjectSpread => {
                let target = read_value(frame, sources[0])?;
                let source = read_value(frame, sources[1])?;
                heap.scope_root(scope, target)?;
                heap.scope_root(scope, source)?;
                for key in heap.own_property_keys(source)? {
                    if let Some(descriptor) = heap.get_own_property_descriptor(source, key)?
                        && descriptor.enumerable
                    {
                        heap.set_property_or_throw(target, key, descriptor.value)?;
                    }
                }
                write_register(heap, frame, destination, RegisterValue::Value(target))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::This => {
                let value = frame.activation.this_value();
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::JavaScript => {
                let callee = read_value(frame, sources[0])?;
                let this_arg = read_value(frame, sources[1])?;
                let arguments = sources[2..]
                    .iter()
                    .map(|register| read_value(frame, *register))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(token) = heap.host_function_token(callee)? {
                    let reentrant_host = if host.registered_function_may_reenter(token) {
                        host.clone_for_reentrant_execution()
                    } else {
                        None
                    };
                    let mut call_context = HostCallContext {
                        heap,
                        state,
                        debugger: debugger.as_deref_mut(),
                        options,
                        parent_depth: frame.depth,
                        this_value: this_arg,
                        module: Some(self),
                        reentrant_host,
                        reentrant_allowed: false,
                        call_site: Some((frame.image.as_ref(), offset)),
                        call_site_location: None,
                        call_site_cache: OnceCell::new(),
                    };
                    match invoke_registered_host_callback(
                        host,
                        &mut call_context,
                        token,
                        &arguments,
                    ) {
                        Ok(HostCallCompletion::Normal(value)) => {
                            call_context.heap.scope_root(scope, value)?;
                            write_register(heap, frame, destination, RegisterValue::Value(value))?;
                            Ok(Step::Continue {
                                next_pc: frame.pc + 1,
                                back_edge: false,
                            })
                        }
                        Ok(HostCallCompletion::Throw(value)) | Err(HostError::Throw(value)) => {
                            call_context.heap.scope_root(scope, value)?;
                            Ok(Step::Complete(ExecutionCompletion::Throw(value)))
                        }
                        Ok(HostCallCompletion::Interrupted(reason)) => {
                            Ok(Step::Complete(ExecutionCompletion::Interrupted(reason)))
                        }
                        Err(HostError::Denied) => Err(InterpreterError::HostCapabilityDenied(
                            "registered host function".to_owned(),
                        )),
                        Err(HostError::WrongRuntime) => Err(InterpreterError::HostRuntimeMismatch),
                        Err(HostError::Runtime(error)) => Err(InterpreterError::Runtime(error)),
                        Err(HostError::Panicked) => Err(InterpreterError::HostCallbackPanicked),
                        Err(HostError::CallbackFailed) => Err(InterpreterError::HostCallbackFailed),
                        Err(HostError::InvalidCompletion) => {
                            Err(InterpreterError::InvalidHostCompletion)
                        }
                    }
                } else {
                    self.prepare_child_call(
                        heap,
                        host,
                        options,
                        state,
                        frame,
                        scope,
                        destination,
                        callee,
                        this_arg,
                        &arguments,
                        PendingKind::Call,
                        offset,
                        debugger,
                    )
                }
            }
            CallKind::Construct => {
                let constructor = read_value(frame, sources[0])?;
                if !heap.is_constructable_function(constructor)? {
                    return Err(InterpreterError::Runtime(HeapError::NotCallable));
                }
                let new_target = read_value(frame, sources[1])?;
                if !heap.is_constructable_function(new_target)? {
                    return Err(InterpreterError::Runtime(HeapError::NotCallable));
                }
                let arguments = sources[2..]
                    .iter()
                    .map(|register| read_value(frame, *register))
                    .collect::<Result<Vec<_>, _>>()?;
                let instance = heap.allocate_object()?;
                heap.scope_root(scope, instance)?;
                let prototype_key = heap.intern_property_key("prototype")?;
                let prototype = heap.get_property(new_target, prototype_key)?;
                let prototype = if matches!(
                    prototype.value_type(),
                    ValueType::Object | ValueType::Function
                ) {
                    Some(prototype)
                } else {
                    None
                };
                if !heap.set_prototype_of(instance, prototype)? {
                    return Err(InterpreterError::Runtime(HeapError::PrototypeCycle));
                }
                if let Some(token) = heap.host_function_token(constructor)? {
                    let reentrant_host = if host.registered_function_may_reenter(token) {
                        host.clone_for_reentrant_execution()
                    } else {
                        None
                    };
                    let mut call_context = HostCallContext {
                        heap,
                        state,
                        debugger: debugger.as_deref_mut(),
                        options,
                        parent_depth: frame.depth,
                        this_value: instance,
                        module: Some(self),
                        reentrant_host,
                        reentrant_allowed: false,
                        call_site: Some((frame.image.as_ref(), offset)),
                        call_site_location: None,
                        call_site_cache: OnceCell::new(),
                    };
                    match invoke_registered_host_callback(
                        host,
                        &mut call_context,
                        token,
                        &arguments,
                    ) {
                        Ok(HostCallCompletion::Normal(value)) => {
                            let result = if matches!(
                                value.value_type(),
                                ValueType::Object | ValueType::Function
                            ) {
                                value
                            } else {
                                instance
                            };
                            call_context.heap.scope_root(scope, result)?;
                            write_register(heap, frame, destination, RegisterValue::Value(result))?;
                            Ok(Step::Continue {
                                next_pc: frame.pc + 1,
                                back_edge: false,
                            })
                        }
                        Ok(HostCallCompletion::Throw(value)) | Err(HostError::Throw(value)) => {
                            call_context.heap.scope_root(scope, value)?;
                            Ok(Step::Complete(ExecutionCompletion::Throw(value)))
                        }
                        Ok(HostCallCompletion::Interrupted(reason)) => {
                            Ok(Step::Complete(ExecutionCompletion::Interrupted(reason)))
                        }
                        Err(HostError::Denied) => Err(InterpreterError::HostCapabilityDenied(
                            "registered constructor".to_owned(),
                        )),
                        Err(HostError::WrongRuntime) => Err(InterpreterError::HostRuntimeMismatch),
                        Err(HostError::Runtime(error)) => Err(InterpreterError::Runtime(error)),
                        Err(HostError::Panicked) => Err(InterpreterError::HostCallbackPanicked),
                        Err(HostError::CallbackFailed) => Err(InterpreterError::HostCallbackFailed),
                        Err(HostError::InvalidCompletion) => {
                            Err(InterpreterError::InvalidHostCompletion)
                        }
                    }
                } else {
                    let _ = heap.function_id(constructor)?;
                    let _ = heap.function_id(new_target)?;
                    self.prepare_child_call(
                        heap,
                        host,
                        options,
                        state,
                        frame,
                        scope,
                        destination,
                        constructor,
                        instance,
                        &arguments,
                        PendingKind::Construct(instance),
                        offset,
                        debugger,
                    )
                }
            }
            CallKind::Host => {
                let capability =
                    read_token(frame, sources[0], ConstantKind::HostCapability)?.to_owned();
                let arguments = sources[1..]
                    .iter()
                    .map(|register| read_value(frame, *register))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut call_context = HostCallContext {
                    heap,
                    state,
                    debugger,
                    options,
                    parent_depth: frame.depth,
                    this_value: Value::undefined(),
                    module: Some(self),
                    reentrant_host: if host.capability_may_reenter(&capability) {
                        host.clone_for_reentrant_execution()
                    } else {
                        None
                    },
                    reentrant_allowed: false,
                    call_site: Some((frame.image.as_ref(), offset)),
                    call_site_location: None,
                    call_site_cache: OnceCell::new(),
                };
                match invoke_host_capability(host, &mut call_context, &capability, &arguments) {
                    Ok(HostCallCompletion::Normal(value)) => {
                        call_context.heap.scope_root(scope, value)?;
                        write_register(heap, frame, destination, RegisterValue::Value(value))?;
                        Ok(Step::Continue {
                            next_pc: frame.pc + 1,
                            back_edge: false,
                        })
                    }
                    Ok(HostCallCompletion::Throw(value)) | Err(HostError::Throw(value)) => {
                        call_context.heap.scope_root(scope, value)?;
                        Ok(Step::Complete(ExecutionCompletion::Throw(value)))
                    }
                    Ok(HostCallCompletion::Interrupted(reason)) => {
                        Ok(Step::Complete(ExecutionCompletion::Interrupted(reason)))
                    }
                    Err(HostError::Denied) => {
                        Err(InterpreterError::HostCapabilityDenied(capability))
                    }
                    Err(HostError::WrongRuntime) => Err(InterpreterError::HostRuntimeMismatch),
                    Err(HostError::Runtime(error)) => Err(InterpreterError::Runtime(error)),
                    Err(HostError::Panicked) => Err(InterpreterError::HostCallbackPanicked),
                    Err(HostError::CallbackFailed) => Err(InterpreterError::HostCallbackFailed),
                    Err(HostError::InvalidCompletion) => {
                        Err(InterpreterError::InvalidHostCompletion)
                    }
                }
            }
            CallKind::PromiseResolve => {
                let value = read_value(frame, sources[0])?;
                let promise = heap.promise_resolve(value)?;
                heap.scope_root(scope, promise)?;
                write_register(heap, frame, destination, RegisterValue::Value(promise))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::PromiseReject => {
                let reason = read_value(frame, sources[0])?;
                let promise = heap.promise_reject(reason)?;
                heap.scope_root(scope, promise)?;
                write_register(heap, frame, destination, RegisterValue::Value(promise))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::PromiseThen => {
                let promise = read_value(frame, sources[0])?;
                let fulfilled = read_value(frame, sources[1])?;
                let rejected = read_value(frame, sources[2])?;
                let on_fulfilled = if fulfilled.value_type() == ValueType::Function {
                    Some(fulfilled)
                } else {
                    None
                };
                let on_rejected = if rejected.value_type() == ValueType::Function {
                    Some(rejected)
                } else {
                    None
                };
                let (child, reaction) = heap.promise_then(promise, on_fulfilled, on_rejected)?;
                heap.scope_root(scope, child)?;
                if let Some(reaction) = reaction {
                    host.enqueue_promise_job(heap, reaction)
                        .map_err(|error| match error {
                            HostError::Runtime(error) => InterpreterError::Runtime(error),
                            HostError::Denied => InterpreterError::HostCapabilityDenied(
                                "PromiseJob enqueue".to_owned(),
                            ),
                            HostError::WrongRuntime => InterpreterError::HostRuntimeMismatch,
                            HostError::Panicked => InterpreterError::HostCallbackPanicked,
                            HostError::CallbackFailed => InterpreterError::HostCallbackFailed,
                            HostError::Throw(_) => InterpreterError::InvalidHostCompletion,
                            HostError::InvalidCompletion => InterpreterError::InvalidHostCompletion,
                        })?;
                }
                write_register(heap, frame, destination, RegisterValue::Value(child))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::GetProperty => {
                let object = read_value(frame, sources[0])?;
                let key = read_value(frame, sources[1])?;
                let key = heap.to_property_key(key)?;
                let value = heap.get_property(object, key)?;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::GetElement => {
                let object = read_value(frame, sources[0])?;
                let key = read_value(frame, sources[1])?;
                let value = heap.get_element(object, key)?;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::SetProperty => {
                let object = read_value(frame, sources[0])?;
                let key = read_value(frame, sources[1])?;
                let value = read_value(frame, sources[2])?;
                let key = heap.to_property_key(key)?;
                heap.set_property_or_throw(object, key, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::SetElement => {
                let object = read_value(frame, sources[0])?;
                let key = read_value(frame, sources[1])?;
                let value = read_value(frame, sources[2])?;
                heap.set_element(object, key, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::MakeClosure => {
                let target_id = read_token(frame, sources[0], ConstantKind::FunctionId)?.to_owned();
                let target = self
                    .functions
                    .get(&target_id)
                    .cloned()
                    .ok_or_else(|| InterpreterError::MissingFunction(target_id.clone()))?;
                if sources.len() != target.captures.len() + 1 {
                    return Err(InterpreterError::InvalidMetadata(format!(
                        "closure target {target_id:?} expects {} captures, received {}",
                        target.captures.len(),
                        sources.len().saturating_sub(1),
                    )));
                }
                for (register, capture) in sources[1..].iter().zip(target.captures.iter()) {
                    match capture.mode {
                        CaptureMode::Cell => match read_register(frame, *register)? {
                            RegisterValue::Cell(binding) if *binding == capture.source_binding => {}
                            _ => return Err(InterpreterError::InvalidRegister(*register)),
                        },
                        CaptureMode::Value => {
                            let actual = read_value(frame, *register)?;
                            let expected = heap.load_binding(
                                frame.activation.environment(),
                                capture.source_binding,
                            )?;
                            let equal = heap.strict_equal(actual, expected)?
                                || matches!(
                                    (actual.as_number(), expected.as_number()),
                                    (Some(left), Some(right)) if left.is_nan() && right.is_nan()
                                );
                            if !equal {
                                return Err(InterpreterError::InvalidRegister(*register));
                            }
                        }
                    }
                }
                let closure = heap.create_closure(
                    &target.definition,
                    frame.activation.environment(),
                    frame.activation.this_value(),
                )?;
                heap.scope_root(scope, closure)?;
                write_register(heap, frame, destination, RegisterValue::Value(closure))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::LoadCapture => {
                let RegisterValue::Cell(binding) = read_register(frame, sources[0])? else {
                    return Err(InterpreterError::InvalidRegister(sources[0]));
                };
                let value = heap.load_binding(frame.activation.environment(), *binding)?;
                heap.scope_root(scope, value)?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::StoreCapture => {
                let RegisterValue::Cell(binding) = read_register(frame, sources[0])? else {
                    return Err(InterpreterError::InvalidRegister(sources[0]));
                };
                let binding = *binding;
                let value = read_value(frame, sources[1])?;
                if frame.image.local_binding_ids.contains(&binding) {
                    if frame.initialized_bindings.contains(&binding) {
                        heap.store_binding(frame.activation.environment(), binding, value)?;
                    } else {
                        heap.initialize_binding(frame.activation.environment(), binding, value)?;
                        frame.initialized_bindings.insert(binding);
                    }
                } else {
                    heap.store_binding(frame.activation.environment(), binding, value)?;
                }
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::MakeCell => {
                let binding = frame
                    .image
                    .register_bindings
                    .get(&destination)
                    .copied()
                    .ok_or(InterpreterError::InvalidRegister(destination))?;
                if !frame.image.local_binding_ids.contains(&binding) {
                    return Err(InterpreterError::InvalidRegister(destination));
                }
                // Runtime has already allocated the traced cell in the activation environment.
                write_register(heap, frame, destination, RegisterValue::Cell(binding))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
            CallKind::StoreBinding => {
                let binding_name =
                    read_token(frame, sources[0], ConstantKind::BindingId)?.to_owned();
                let binding_register = frame
                    .image
                    .binding_registers
                    .get(&binding_name)
                    .copied()
                    .ok_or_else(|| {
                        InterpreterError::InvalidMetadata(format!(
                            "StoreBinding refers to unknown binding {binding_name:?}"
                        ))
                    })?;
                let binding = frame
                    .image
                    .register_bindings
                    .get(&binding_register)
                    .copied()
                    .ok_or(InterpreterError::InvalidRegister(binding_register))?;
                let value = read_value(frame, sources[1])?;
                if frame.initialized_bindings.contains(&binding) {
                    heap.store_binding(frame.activation.environment(), binding, value)?;
                } else {
                    heap.initialize_binding(frame.activation.environment(), binding, value)?;
                    frame.initialized_bindings.insert(binding);
                }
                write_register(heap, frame, binding_register, RegisterValue::Value(value))?;
                write_register(heap, frame, destination, RegisterValue::Value(value))?;
                Ok(Step::Continue {
                    next_pc: frame.pc + 1,
                    back_edge: false,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_child_call<H: Host + ?Sized>(
        &self,
        heap: &mut Heap,
        host: &mut H,
        options: &ExecutionOptions,
        state: &mut ExecutionState,
        caller: &mut VmFrame,
        scope: ScopeToken,
        destination: u16,
        callee: Value,
        this_argument: Value,
        arguments: &[Value],
        pending_kind: PendingKind,
        offset: u32,
        debugger: Option<&mut DebuggerSession>,
    ) -> Result<Step, InterpreterError> {
        if let Some(reason) = state.poll(true) {
            return Ok(Step::Complete(ExecutionCompletion::Interrupted(reason)));
        }
        let runtime_id = heap.function_id(callee)?.0;
        let function_id = self.runtime_functions.get(&runtime_id).ok_or_else(|| {
            InterpreterError::MissingFunction(format!(
                "Runtime function identity {runtime_id} at byte offset {offset}"
            ))
        })?;
        let image = self
            .functions
            .get(function_id)
            .cloned()
            .ok_or_else(|| InterpreterError::MissingFunction(function_id.clone()))?;
        let call_limit = caller
            .call_depth_limit
            .min(image.max_call_depth)
            .min(options.max_call_depth);
        if caller.depth >= call_limit {
            return Err(InterpreterError::CallDepthExceeded { limit: call_limit });
        }
        let child_stack_bytes = VmFrame::estimated_stack_bytes(&image);
        let requested_stack_bytes = state.active_stack_bytes.saturating_add(child_stack_bytes);
        if requested_stack_bytes > options.max_stack_bytes {
            return Err(InterpreterError::StackQuotaExceeded {
                limit_bytes: options.max_stack_bytes,
                requested_bytes: requested_stack_bytes,
            });
        }

        // Only ordinary, receiver-free calls may use the first native profile.
        // Under a debugger, only version-2 entries with verified safepoint maps stay native.
        let native_debug_allowed =
            debugger.is_none() || host.native_f64_debug_polling_enabled(&image.id);
        let ordinary_call = matches!(&pending_kind, PendingKind::Call);
        let receiver_free = this_argument.is_undefined();
        let native_dispatch_allowed = ordinary_call && receiver_free && native_debug_allowed;
        let trace_native_dispatch = native_dispatch_trace_enabled();
        if trace_native_dispatch {
            println!(
                "OGMA_NATIVE_DISPATCH_DETAIL function_id={} function_name={} ordinary_call={} receiver_undefined={} debugger_allowed={} argument_count={} eligible={}",
                function_id,
                image.name,
                ordinary_call,
                receiver_free,
                native_debug_allowed,
                arguments.len(),
                native_dispatch_allowed,
            );
        }
        if native_dispatch_allowed {
            let native_result = {
                let mut call_context = HostCallContext {
                    heap,
                    state,
                    debugger,
                    options,
                    parent_depth: caller.depth,
                    this_value: this_argument,
                    module: Some(self),
                    reentrant_host: None,
                    reentrant_allowed: false,
                    call_site: Some((caller.image.as_ref(), offset)),
                    call_site_location: None,
                    call_site_cache: OnceCell::new(),
                };
                host.call_native_f64_with_context(&mut call_context, function_id, arguments)
            };
            if trace_native_dispatch {
                match &native_result {
                    Ok(Some(_)) => println!(
                        "OGMA_NATIVE_DISPATCH_DETAIL function_id={} result=native_entered",
                        function_id
                    ),
                    Ok(None) => println!(
                        "OGMA_NATIVE_DISPATCH_DETAIL function_id={} result=portable_fallback",
                        function_id
                    ),
                    Err(error) => println!(
                        "OGMA_NATIVE_DISPATCH_DETAIL function_id={} result=error error={error:?}",
                        function_id
                    ),
                }
            }
            match native_result {
                Ok(Some(HostCallCompletion::Normal(value))) => {
                    heap.scope_root(scope, value)?;
                    write_register(heap, caller, destination, RegisterValue::Value(value))?;
                    return Ok(Step::Continue {
                        next_pc: caller.pc + 1,
                        back_edge: false,
                    });
                }
                Ok(Some(HostCallCompletion::Throw(value))) => {
                    heap.scope_root(scope, value)?;
                    return Ok(Step::Complete(ExecutionCompletion::Throw(value)));
                }
                Ok(Some(HostCallCompletion::Interrupted(reason))) => {
                    return Ok(Step::Complete(ExecutionCompletion::Interrupted(reason)));
                }
                Ok(None) => {}
                Err(HostError::Denied) => {
                    return Err(InterpreterError::HostCapabilityDenied(
                        "native function entry".to_owned(),
                    ));
                }
                Err(HostError::WrongRuntime) => return Err(InterpreterError::HostRuntimeMismatch),
                Err(HostError::Runtime(error)) => return Err(InterpreterError::Runtime(error)),
                Err(HostError::Panicked) => return Err(InterpreterError::HostCallbackPanicked),
                Err(HostError::CallbackFailed) => return Err(InterpreterError::HostCallbackFailed),
                Err(HostError::InvalidCompletion) => {
                    return Err(InterpreterError::InvalidHostCompletion);
                }
                Err(HostError::Throw(value)) => {
                    heap.scope_root(scope, value)?;
                    return Ok(Step::Complete(ExecutionCompletion::Throw(value)));
                }
            }
        }

        let activation = heap.enter_function_call(
            callee,
            &image.definition,
            this_argument,
            arguments,
            options.global_this,
        )?;
        let child = match VmFrame::new(
            heap,
            image,
            activation,
            callee,
            arguments,
            caller.depth + 1,
            call_limit,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = heap.leave_function_call(activation);
                return Err(error);
            }
        };
        Ok(Step::PushFrame {
            child: Box::new(child),
            pending_kind,
            destination,
        })
    }

    fn unwind_frames(
        &self,
        heap: &mut Heap,
        frames: &mut Vec<VmFrame>,
        _debugger: Option<&mut DebuggerSession>,
    ) -> Result<(), InterpreterError> {
        #[cfg(any(debug_assertions, feature = "debugger"))]
        let mut debugger = _debugger;
        let mut first_error = None;
        while let Some(frame) = frames.pop() {
            #[cfg(any(debug_assertions, feature = "debugger"))]
            if let Some(session) = debugger.as_deref_mut() {
                session.frame_exited(frame.id);
            }
            if let Err(error) = heap.close_scope(frame.root_scope) {
                first_error.get_or_insert(InterpreterError::Runtime(error));
            }
            if let Err(error) = heap.leave_function_call(frame.activation) {
                first_error.get_or_insert(InterpreterError::Runtime(error));
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

struct RawBinding {
    id: String,
    kind: String,
}

struct RawCapture {
    id: String,
    source_environment: String,
    binding: String,
    mode: CaptureMode,
}

struct RawFunction {
    artifact: VerifiedArtifact,
    id: String,
    name: String,
    environment_id: String,
    parent_environment: Option<String>,
    parameter_count: usize,
    register_count: usize,
    max_call_depth: u32,
    bindings: Vec<RawBinding>,
    captures: Vec<RawCapture>,
    binding_registers: HashMap<String, u16>,
}

impl RawFunction {
    fn parse(artifact: VerifiedArtifact) -> Result<Self, InterpreterError> {
        let metadata = artifact
            .manifest
            .get("metadata")
            .ok_or_else(|| InterpreterError::InvalidMetadata("metadata is missing".to_owned()))?;
        if metadata.get("execution_model").and_then(JsonValue::as_str) != Some("register") {
            return Err(InterpreterError::InvalidMetadata(
                "only the M1 register execution model is supported".to_owned(),
            ));
        }
        let id = required_string(metadata.pointer("/function/id"), "function.id")?.to_owned();
        let name = required_string(metadata.pointer("/function/name"), "function.name")?.to_owned();
        let environment_id =
            required_string(metadata.pointer("/environment/id"), "environment.id")?.to_owned();
        let parent_environment = metadata
            .pointer("/environment/parent")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let parameter_count = required_usize(
            metadata.pointer("/frame_layout/parameter_count"),
            "frame_layout.parameter_count",
        )?;
        let register_count = required_usize(
            metadata.pointer("/frame_layout/register_count"),
            "frame_layout.register_count",
        )?;
        let max_call_depth = required_u32(
            artifact.manifest.pointer("/resource_limits/max_call_depth"),
            "resource_limits.max_call_depth",
        )?;
        if register_count == 0 || register_count > u16::MAX as usize + 1 {
            return Err(InterpreterError::InvalidMetadata(format!(
                "function {id:?} declares invalid register count {register_count}"
            )));
        }

        let binding_values = metadata
            .pointer("/environment/bindings")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "function {id:?} has no environment binding array"
                ))
            })?;
        let mut bindings = Vec::with_capacity(binding_values.len());
        let mut binding_names = HashSet::new();
        for binding in binding_values {
            let binding_id = required_string(binding.get("id"), "environment binding id")?;
            if !binding_names.insert(binding_id.to_owned()) {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "function {id:?} repeats binding {binding_id:?}"
                )));
            }
            let kind = required_string(binding.get("kind"), "environment binding kind")?;
            if !matches!(kind, "var" | "let" | "const" | "parameter" | "import") {
                return Err(InterpreterError::UnsupportedOperation(
                    "unsupported lexical binding kind",
                ));
            }
            let mutable = binding
                .get("mutable")
                .and_then(JsonValue::as_bool)
                .ok_or_else(|| {
                    InterpreterError::InvalidMetadata(format!(
                        "binding {binding_id:?} has no mutability metadata"
                    ))
                })?;
            if (matches!(kind, "const" | "import")) == mutable {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "binding {binding_id:?} has inconsistent kind/mutability metadata"
                )));
            }
            bindings.push(RawBinding {
                id: binding_id.to_owned(),
                kind: kind.to_owned(),
            });
        }

        let capture_values = metadata
            .pointer("/environment/captures")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!("function {id:?} has no capture array"))
            })?;
        let mut captures = Vec::with_capacity(capture_values.len());
        let mut capture_ids = HashSet::new();
        for capture in capture_values {
            let capture_id = required_string(capture.get("id"), "capture id")?;
            if !capture_ids.insert(capture_id.to_owned()) {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "function {id:?} repeats capture alias {capture_id:?}"
                )));
            }
            let source_environment = required_string(
                capture.get("source_environment"),
                "capture source environment",
            )?;
            let binding = required_string(capture.get("binding"), "capture source binding")?;
            let mutable = capture
                .get("mutable")
                .and_then(JsonValue::as_bool)
                .ok_or_else(|| {
                    InterpreterError::InvalidMetadata(format!(
                        "capture {capture_id:?} has no mutability metadata"
                    ))
                })?;
            let mode = match required_string(capture.get("mode"), "capture mode")? {
                "cell" => CaptureMode::Cell,
                "value" if !mutable => CaptureMode::Value,
                _ => {
                    return Err(InterpreterError::InvalidMetadata(format!(
                        "capture {capture_id:?} has inconsistent mode/mutability metadata"
                    )));
                }
            };
            captures.push(RawCapture {
                id: capture_id.to_owned(),
                source_environment: source_environment.to_owned(),
                binding: binding.to_owned(),
                mode,
            });
        }

        let locations = metadata
            .pointer("/environment/locations")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "function {id:?} has no binding location array"
                ))
            })?;
        let mut binding_registers = HashMap::new();
        for location in locations {
            let binding = required_string(location.get("binding"), "binding location id")?;
            if required_string(location.get("kind"), "binding location kind")? != "register" {
                return Err(InterpreterError::UnsupportedOperation(
                    "non-register lexical storage",
                ));
            }
            let register = u16::try_from(required_u32(
                location.get("index"),
                "binding location index",
            )?)
            .map_err(|_| {
                InterpreterError::InvalidMetadata(format!(
                    "binding {binding:?} register index exceeds encoded width"
                ))
            })?;
            if register as usize >= register_count
                || !binding_names.contains(binding)
                || binding_registers
                    .insert(binding.to_owned(), register)
                    .is_some()
            {
                return Err(InterpreterError::InvalidMetadata(format!(
                    "binding {binding:?} has an invalid or duplicate register location"
                )));
            }
        }
        if binding_registers.len() != bindings.len() {
            return Err(InterpreterError::InvalidMetadata(format!(
                "function {id:?} does not assign one register to every lexical binding"
            )));
        }
        if artifact.entry_registers.len() != parameter_count + captures.len() {
            return Err(InterpreterError::InvalidMetadata(format!(
                "function {id:?} has inconsistent parameter/capture entry registers"
            )));
        }

        Ok(Self {
            artifact,
            id,
            name,
            environment_id,
            parent_environment,
            parameter_count,
            register_count,
            max_call_depth,
            bindings,
            captures,
            binding_registers,
        })
    }
}

const NO_SOURCE_MAP_INDEX: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct IndexedSourceLocation {
    record_index: u32,
    file_index: u32,
}

struct SourceMapRangeGroup {
    start_offset: u64,
    end_offset: u64,
    start_index: usize,
    end_index: usize,
}

struct FunctionSourceMapIndex {
    locations_by_instruction: Vec<IndexedSourceLocation>,
    lexical_scope_groups: Vec<SourceMapRangeGroup>,
    variable_location_groups: Vec<SourceMapRangeGroup>,
    code_generation_id: Option<String>,
    code_generation_version: Option<String>,
}

impl FunctionSourceMapIndex {
    fn build(artifact: &VerifiedArtifact, offset_to_index: &HashMap<u32, usize>) -> Self {
        let source_map = artifact.source_map.as_ref();
        let mut locations_by_instruction = if source_map.is_some() {
            vec![
                IndexedSourceLocation {
                    record_index: NO_SOURCE_MAP_INDEX,
                    file_index: NO_SOURCE_MAP_INDEX,
                };
                offset_to_index.len()
            ]
        } else {
            Vec::new()
        };
        let files = source_map
            .and_then(|map| map.get("files"))
            .and_then(JsonValue::as_array);
        let file_indices = files.map(|files| {
            files
                .iter()
                .enumerate()
                .filter_map(|(index, file)| {
                    Some((file.get("id")?.as_str()?, u32::try_from(index).ok()?))
                })
                .collect::<HashMap<_, _>>()
        });
        if let Some(locations) = source_map
            .and_then(|map| map.get("locations"))
            .and_then(JsonValue::as_array)
        {
            for (record_index, record) in locations.iter().enumerate() {
                let Some(offset) = record
                    .get("offset")
                    .and_then(JsonValue::as_u64)
                    .and_then(|offset| u32::try_from(offset).ok())
                else {
                    continue;
                };
                let Some(instruction_index) = offset_to_index.get(&offset).copied() else {
                    continue;
                };
                let file_index = record
                    .get("source")
                    .and_then(|source| source.get("file"))
                    .and_then(JsonValue::as_str)
                    .and_then(|file_id| file_indices.as_ref()?.get(file_id).copied())
                    .unwrap_or(NO_SOURCE_MAP_INDEX);
                locations_by_instruction[instruction_index] = IndexedSourceLocation {
                    record_index: u32::try_from(record_index).unwrap_or(NO_SOURCE_MAP_INDEX),
                    file_index,
                };
            }
        }

        let lexical_scope_groups = source_map
            .and_then(|map| map.get("lexical_scopes"))
            .and_then(JsonValue::as_array)
            .map_or_else(Vec::new, |records| build_source_map_range_groups(records));
        let variable_location_groups = source_map
            .and_then(|map| map.get("variable_locations"))
            .and_then(JsonValue::as_array)
            .map_or_else(Vec::new, |records| build_source_map_range_groups(records));
        let metadata = artifact.manifest.get("metadata");

        Self {
            locations_by_instruction,
            lexical_scope_groups,
            variable_location_groups,
            code_generation_id: metadata
                .and_then(|metadata| metadata.pointer("/code_generation/id"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
            code_generation_version: metadata
                .and_then(|metadata| metadata.pointer("/code_generation/version"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
        }
    }
}

fn build_source_map_range_groups(records: &[JsonValue]) -> Vec<SourceMapRangeGroup> {
    let mut groups = Vec::<SourceMapRangeGroup>::new();
    for (index, record) in records.iter().enumerate() {
        let Some(start_offset) = record.get("start_offset").and_then(JsonValue::as_u64) else {
            continue;
        };
        let Some(end_offset) = record.get("end_offset").and_then(JsonValue::as_u64) else {
            continue;
        };
        if let Some(previous) = groups.last_mut()
            && previous.end_index == index
            && previous.start_offset == start_offset
            && previous.end_offset == end_offset
        {
            previous.end_index = index + 1;
        } else {
            groups.push(SourceMapRangeGroup {
                start_offset,
                end_offset,
                start_index: index,
                end_index: index + 1,
            });
        }
    }
    groups
}

fn materialize_source_map_ranges(
    records: Option<&Vec<JsonValue>>,
    groups: &[SourceMapRangeGroup],
    byte_offset: u32,
) -> Vec<JsonValue> {
    let Some(records) = records else {
        return Vec::new();
    };
    let offset = u64::from(byte_offset);
    let mut output = Vec::new();
    for group in groups {
        if group.start_offset <= offset
            && offset < group.end_offset
            && let Some(matches) = records.get(group.start_index..group.end_index)
        {
            output.extend(matches.iter().cloned());
        }
    }
    output
}

struct FunctionImage {
    artifact: VerifiedArtifact,
    id: String,
    name: String,
    environment_id: String,
    parameter_count: usize,
    register_count: usize,
    max_call_depth: u32,
    captures: Vec<ImageCapture>,
    binding_registers: HashMap<String, u16>,
    register_bindings: HashMap<u16, BindingId>,
    local_binding_ids: HashSet<BindingId>,
    var_binding_ids: HashSet<BindingId>,
    const_binding_ids: HashSet<BindingId>,
    offset_to_index: HashMap<u32, usize>,
    source_map_index: OnceCell<FunctionSourceMapIndex>,
    definition: FunctionDefinition,
}

struct ImageCapture {
    alias_binding: BindingId,
    source_binding: BindingId,
    mode: CaptureMode,
}

impl FunctionImage {
    fn build(
        raw: RawFunction,
        runtime_id: FunctionId,
        binding_ids: &HashMap<(String, String), BindingId>,
        forwarded_capture_bindings: &HashMap<(String, String, String), BindingId>,
    ) -> Result<Self, InterpreterError> {
        let mut locals = Vec::with_capacity(raw.bindings.len());
        let mut register_bindings = HashMap::new();
        let mut local_binding_ids = HashSet::new();
        let mut var_binding_ids = HashSet::new();
        let mut const_binding_ids = HashSet::new();

        for binding in &raw.bindings {
            let key = (raw.environment_id.clone(), binding.id.clone());
            let id = binding_ids
                .get(&key)
                .copied()
                .ok_or(InterpreterError::IdentitySpaceExceeded)?;
            local_binding_ids.insert(id);
            let definition = match binding.kind.as_str() {
                "var" => {
                    var_binding_ids.insert(id);
                    BindingDefinition::mutable(id, Value::undefined())
                }
                "let" | "parameter" => BindingDefinition::uninitialized(id, true),
                "const" | "import" => {
                    if binding.kind == "const" {
                        const_binding_ids.insert(id);
                    }
                    BindingDefinition::uninitialized(id, false)
                }
                _ => {
                    return Err(InterpreterError::UnsupportedOperation(
                        "catch/import binding",
                    ));
                }
            };
            locals.push(definition);
            if let Some(register) = raw.binding_registers.get(&binding.id) {
                register_bindings.insert(*register, id);
            }
        }

        let mut captures = Vec::with_capacity(raw.captures.len());
        let mut runtime_captures = Vec::with_capacity(raw.captures.len());
        for capture in &raw.captures {
            let parent_environment = raw.parent_environment.as_deref().ok_or_else(|| {
                InterpreterError::InvalidMetadata(format!(
                    "capturing function {:?} has no parent environment",
                    raw.id
                ))
            })?;
            let source_binding = if capture.source_environment == parent_environment {
                let source_key = (capture.source_environment.clone(), capture.binding.clone());
                binding_ids
                    .get(&source_key)
                    .copied()
                    .ok_or(InterpreterError::IdentitySpaceExceeded)?
            } else {
                let forwarded_key = (
                    parent_environment.to_owned(),
                    capture.source_environment.clone(),
                    capture.binding.clone(),
                );
                forwarded_capture_bindings.get(&forwarded_key).copied()
                    .ok_or_else(|| InterpreterError::InvalidMetadata(format!(
                        "parent environment {parent_environment:?} does not expose captured binding {:?}",
                        capture.binding
                    )))?
            };
            let alias_key = (closure_environment_key(&raw.id), capture.id.clone());
            let alias_binding = binding_ids
                .get(&alias_key)
                .copied()
                .ok_or(InterpreterError::IdentitySpaceExceeded)?;
            captures.push(ImageCapture {
                alias_binding,
                source_binding,
                mode: capture.mode,
            });
            runtime_captures.push(CaptureDefinition {
                source: source_binding,
                alias: alias_binding,
                mode: capture.mode,
            });
        }

        let definition = FunctionDefinition {
            id: runtime_id,
            parameters: Vec::new(),
            locals,
            captures: runtime_captures,
            // The current OGMB v1 metadata does not yet encode arrow/strict flags.
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let offset_to_index = raw
            .artifact
            .instructions
            .iter()
            .enumerate()
            .map(|(index, instruction)| (instruction.offset, index))
            .collect::<HashMap<_, _>>();

        Ok(Self {
            artifact: raw.artifact,
            id: raw.id,
            name: raw.name,
            environment_id: raw.environment_id,
            parameter_count: raw.parameter_count,
            register_count: raw.register_count,
            max_call_depth: raw.max_call_depth,
            captures,
            binding_registers: raw.binding_registers,
            register_bindings,
            local_binding_ids,
            var_binding_ids,
            const_binding_ids,
            offset_to_index,
            source_map_index: OnceCell::new(),
            definition,
        })
    }

    fn location(&self, byte_offset: u32) -> Option<InstructionLocation> {
        let instruction_index = self.offset_to_index.get(&byte_offset).copied()?;
        self.artifact.manifest.get("metadata")?;
        let source_map_index = self
            .source_map_index
            .get_or_init(|| FunctionSourceMapIndex::build(&self.artifact, &self.offset_to_index));
        let source_map = self.artifact.source_map.as_ref();
        let source_record = source_map_index
            .locations_by_instruction
            .get(instruction_index)
            .copied();
        let source_locations = source_map
            .and_then(|map| map.get("locations"))
            .and_then(JsonValue::as_array);
        let source = source_record
            .filter(|index| index.record_index != NO_SOURCE_MAP_INDEX)
            .and_then(|index| source_locations?.get(index.record_index as usize))
            .and_then(|record| record.get("source"))
            .cloned();
        let source_files = source_map
            .and_then(|map| map.get("files"))
            .and_then(JsonValue::as_array);
        let source_file = source_record
            .filter(|index| index.file_index != NO_SOURCE_MAP_INDEX)
            .and_then(|index| source_files?.get(index.file_index as usize))
            .cloned();
        let lexical_scopes = materialize_source_map_ranges(
            source_map
                .and_then(|map| map.get("lexical_scopes"))
                .and_then(JsonValue::as_array),
            &source_map_index.lexical_scope_groups,
            byte_offset,
        );
        let variable_locations = materialize_source_map_ranges(
            source_map
                .and_then(|map| map.get("variable_locations"))
                .and_then(JsonValue::as_array),
            &source_map_index.variable_location_groups,
            byte_offset,
        );
        Some(InstructionLocation {
            function_id: self.id.clone(),
            function_name: self.name.clone(),
            byte_offset,
            code_generation_id: source_map_index.code_generation_id.clone(),
            code_generation_version: source_map_index.code_generation_version.clone(),
            source,
            source_file,
            lexical_scopes,
            variable_locations,
        })
    }
}

fn closure_environment_key(function_id: &str) -> String {
    format!("$closure:{function_id}")
}

fn required_string<'a>(
    value: Option<&'a JsonValue>,
    path: &str,
) -> Result<&'a str, InterpreterError> {
    value
        .and_then(JsonValue::as_str)
        .ok_or_else(|| InterpreterError::InvalidMetadata(format!("{path} must be a string")))
}

fn required_u32(value: Option<&JsonValue>, path: &str) -> Result<u32, InterpreterError> {
    value
        .and_then(JsonValue::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| InterpreterError::InvalidMetadata(format!("{path} must be uint32")))
}

fn required_usize(value: Option<&JsonValue>, path: &str) -> Result<usize, InterpreterError> {
    value
        .and_then(JsonValue::as_u64)
        .and_then(|number| usize::try_from(number).ok())
        .ok_or_else(|| InterpreterError::InvalidMetadata(format!("{path} must be unsigned")))
}

fn validate_options(options: &ExecutionOptions) -> Result<(), InterpreterError> {
    if options.max_call_depth == 0 {
        return Err(InterpreterError::InvalidOptions(
            "max_call_depth must be positive",
        ));
    }
    if options.interrupt_poll_interval == 0 {
        return Err(InterpreterError::InvalidOptions(
            "interrupt_poll_interval must be positive",
        ));
    }
    if options.max_stack_bytes == 0 {
        return Err(InterpreterError::InvalidOptions(
            "max_stack_bytes must be positive",
        ));
    }
    if options
        .time_budget
        .is_some_and(|budget| Instant::now().checked_add(budget).is_none())
    {
        return Err(InterpreterError::InvalidOptions(
            "time_budget overflows monotonic clock",
        ));
    }
    Ok(())
}

struct ExecutionState {
    fuel_remaining: u64,
    instructions_executed: u64,
    native_interruption: Option<ExecutionInterruption>,
    max_call_depth_reached: u32,
    cancellation: Option<CancellationToken>,
    deadline: Option<Instant>,
    poll_interval: u64,
    last_location: Option<(Rc<FunctionImage>, u32)>,
    capture_last_location: bool,
    active_stack_bytes: usize,
    max_stack_bytes_reached: usize,
    call_stack: Vec<ActiveExecutionFrame>,
    next_frame_id: u64,
    exception_stack: Option<Vec<ExecutionFrameSnapshot>>,
    exception_frames: Option<Vec<ActiveExecutionFrame>>,
}

#[cfg(any(debug_assertions, feature = "debugger"))]
#[derive(Clone)]
struct InterpreterFrameInspection {
    image: Rc<FunctionImage>,
    activation: CallActivation,
    registers: Vec<RegisterValue>,
}

#[derive(Clone)]
struct ActiveExecutionFrame {
    id: u64,
    snapshot: ExecutionFrameSnapshot,
    interpreter_location: Option<(Rc<FunctionImage>, u32)>,
    vm_frame_id: Option<u64>,
    #[cfg(any(debug_assertions, feature = "debugger"))]
    debugger_frame: Option<InterpreterFrameInspection>,
    native_frame_token: Option<NativeFrameToken>,
    #[cfg(any(debug_assertions, feature = "debugger"))]
    native_offset: Option<u32>,
    caller_function_id: Option<String>,
}

impl ExecutionState {
    fn push_host_callback_frame(
        &mut self,
        function_id: String,
        function_name: String,
        location: Option<InstructionLocation>,
    ) -> Result<ExecutionFrameToken, InterpreterError> {
        let caller_function_id = self.current_interpreter_function_id();
        let token = self.push_frame(ExecutionFrameSnapshot {
            kind: ExecutionFrameKind::HostCallback,
            function_id,
            function_name,
            closure_context: None,
            location,
        })?;
        self.call_stack
            .last_mut()
            .ok_or(InterpreterError::InvalidExecutionFrame)?
            .caller_function_id = caller_function_id;
        Ok(token)
    }

    fn current_interpreter_function_id(&self) -> Option<String> {
        self.call_stack
            .iter()
            .rev()
            .find(|frame| frame.snapshot.kind == ExecutionFrameKind::Interpreter)
            .map(|frame| frame.snapshot.function_id.clone())
    }

    fn new(options: &ExecutionOptions) -> Result<Self, InterpreterError> {
        let relative_deadline = match options.time_budget {
            Some(budget) => Some(Instant::now().checked_add(budget).ok_or(
                InterpreterError::InvalidOptions("time_budget overflows monotonic clock"),
            )?),
            None => None,
        };
        let deadline = match (options.deadline, relative_deadline) {
            (Some(explicit), Some(relative)) => Some(explicit.min(relative)),
            (Some(explicit), None) => Some(explicit),
            (None, Some(relative)) => Some(relative),
            (None, None) => None,
        };
        Ok(Self {
            fuel_remaining: options.instruction_budget,
            instructions_executed: 0,
            native_interruption: None,
            max_call_depth_reached: 0,
            cancellation: options.cancellation.clone(),
            deadline,
            poll_interval: u64::from(options.interrupt_poll_interval),
            last_location: None,
            capture_last_location: options.capture_last_location,
            active_stack_bytes: 0,
            max_stack_bytes_reached: 0,
            call_stack: Vec::new(),
            next_frame_id: 1,
            exception_stack: None,
            exception_frames: None,
        })
    }

    fn push_frame(
        &mut self,
        snapshot: ExecutionFrameSnapshot,
    ) -> Result<ExecutionFrameToken, InterpreterError> {
        self.call_stack
            .try_reserve(1)
            .map_err(|_| InterpreterError::Runtime(HeapError::AllocationFailed))?;
        let id = self.next_frame_id;
        self.next_frame_id = self
            .next_frame_id
            .checked_add(1)
            .ok_or(InterpreterError::IdentitySpaceExceeded)?;
        self.call_stack.push(ActiveExecutionFrame {
            id,
            snapshot,
            interpreter_location: None,
            vm_frame_id: None,
            #[cfg(any(debug_assertions, feature = "debugger"))]
            debugger_frame: None,
            native_frame_token: None,
            #[cfg(any(debug_assertions, feature = "debugger"))]
            native_offset: None,
            caller_function_id: None,
        });
        Ok(ExecutionFrameToken(id))
    }

    #[cfg(any(debug_assertions, feature = "debugger"))]
    fn capture_interpreter_frame(&mut self, frame: &VmFrame) -> Result<(), InterpreterError> {
        let mut registers = Vec::new();
        registers
            .try_reserve_exact(frame.registers.len())
            .map_err(|_| InterpreterError::Runtime(HeapError::AllocationFailed))?;
        for value in &frame.registers {
            registers.push(match value {
                RegisterValue::Value(_) | RegisterValue::Cell(_) => value.clone(),
                RegisterValue::Uninitialized | RegisterValue::Token { .. } => {
                    RegisterValue::Uninitialized
                }
            });
        }
        let active = self
            .call_stack
            .iter_mut()
            .rev()
            .find(|active| active.vm_frame_id == Some(frame.id))
            .ok_or(InterpreterError::InvalidExecutionFrame)?;
        active.debugger_frame = Some(InterpreterFrameInspection {
            image: Rc::clone(&frame.image),
            activation: frame.activation,
            registers,
        });
        Ok(())
    }

    fn bind_vm_frame_id(&mut self, frame_id: Option<u64>) -> Result<(), InterpreterError> {
        let frame = self
            .call_stack
            .last_mut()
            .ok_or(InterpreterError::InvalidExecutionFrame)?;
        if frame.snapshot.kind != ExecutionFrameKind::Interpreter || frame.vm_frame_id.is_some() {
            return Err(InterpreterError::InvalidExecutionFrame);
        }
        frame.vm_frame_id = frame_id;
        Ok(())
    }

    fn validate_top_frame(&self, token: ExecutionFrameToken) -> Result<(), InterpreterError> {
        if self.call_stack.last().map(|frame| frame.id) != Some(token.0) {
            return Err(InterpreterError::InvalidExecutionFrame);
        }
        Ok(())
    }

    fn pop_frame(&mut self, token: ExecutionFrameToken) -> Result<(), InterpreterError> {
        self.validate_top_frame(token)?;
        self.call_stack.pop();
        Ok(())
    }

    fn truncate_frames(&mut self, length: usize) {
        self.call_stack.truncate(length);
    }

    fn update_interpreter_location(&mut self, image: &Rc<FunctionImage>, offset: u32) {
        if let Some(frame) = self.call_stack.last_mut()
            && frame.snapshot.kind == ExecutionFrameKind::Interpreter
        {
            // Keep the hot dispatch path to one cheap Rc clone and an offset
            // write. Materialize full source/lexical metadata only if a Throw
            // captures the mixed stack.
            frame.interpreter_location = Some((Rc::clone(image), offset));
        }
    }

    fn capture_exception_stack(&mut self) {
        if self.exception_stack.is_none() {
            self.exception_frames = Some(self.call_stack.clone());
            self.exception_stack = Some(
                self.call_stack
                    .iter()
                    .map(|frame| {
                        let mut snapshot = frame.snapshot.clone();
                        if let Some((image, offset)) = &frame.interpreter_location {
                            snapshot.location = image.location(*offset);
                        }
                        snapshot
                    })
                    .collect(),
            );
        }
    }

    fn clear_exception_stack(&mut self) {
        self.exception_stack = None;
        self.exception_frames = None;
    }

    fn poll(&self, force: bool) -> Option<ExecutionInterruption> {
        if let Some(reason) = self.native_interruption {
            return Some(reason);
        }
        if !force
            && !self
                .instructions_executed
                .is_multiple_of(self.poll_interval)
        {
            return None;
        }
        if self
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Some(ExecutionInterruption::Cancelled);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Some(ExecutionInterruption::DeadlineExceeded);
        }
        None
    }

    fn poll_native_execution(
        &mut self,
        completed_work_units: u64,
        will_continue: bool,
        maximum_work_window: u32,
    ) -> Result<Option<ExecutionInterruption>, NativeExecutionPollError> {
        let maximum = u64::from(maximum_work_window);
        if completed_work_units > maximum {
            return Err(NativeExecutionPollError::WorkWindowExceeded {
                maximum,
                requested: completed_work_units,
            });
        }
        if let Some(reason) = self.native_interruption {
            return Ok(Some(reason));
        }

        let exceeded_fuel = completed_work_units > self.fuel_remaining;
        self.instructions_executed = self
            .instructions_executed
            .saturating_add(completed_work_units);
        self.fuel_remaining = self.fuel_remaining.saturating_sub(completed_work_units);

        // Cancellation/deadline take precedence when both are observed at the
        // same safe point, matching interpreter callback-return polling.
        let reason = self.poll(true).or_else(|| {
            (exceeded_fuel || (will_continue && self.fuel_remaining == 0))
                .then_some(ExecutionInterruption::FuelExhausted)
        });
        if let Some(reason) = reason {
            self.native_interruption = Some(reason);
        }
        Ok(reason)
    }

    fn last_location(&self) -> Option<InstructionLocation> {
        self.last_location
            .as_ref()
            .and_then(|(image, offset)| image.location(*offset))
    }

    fn report(&self, completion: ExecutionCompletion) -> ExecutionReport {
        ExecutionReport {
            completion,
            stack_trace: self.exception_stack.clone().unwrap_or_default(),
            instructions_executed: self.instructions_executed,
            fuel_remaining: self.fuel_remaining,
            max_call_depth_reached: self.max_call_depth_reached,
            max_stack_bytes_reached: self.max_stack_bytes_reached,
            last_location: self
                .capture_last_location
                .then(|| self.last_location())
                .flatten(),
        }
    }
}

#[derive(Clone)]
enum RegisterValue {
    Uninitialized,
    Value(Value),
    Token { kind: ConstantKind, value: String },
    Cell(BindingId),
}

const VM_FRAME_ENVIRONMENT_ROOT_SLOT: usize = 0;
const VM_FRAME_THIS_ROOT_SLOT: usize = 1;
const VM_FRAME_FUNCTION_ROOT_SLOT: usize = 2;
const VM_FRAME_REGISTER_ROOT_START: usize = 3;
const VM_FRAME_SCRATCH_ROOT_SLOTS: usize = 8;

struct VmFrame {
    #[cfg(any(debug_assertions, feature = "debugger"))]
    id: u64,
    #[cfg(any(debug_assertions, feature = "debugger"))]
    last_offset: Option<u32>,
    image: Rc<FunctionImage>,
    activation: CallActivation,
    registers: Vec<RegisterValue>,
    initialized_bindings: HashSet<BindingId>,
    pc: usize,
    depth: u32,
    call_depth_limit: u32,
    entry_poll: bool,
    root_scope: ScopeToken,
    pending_call: Option<PendingCall>,
    stack_bytes: usize,
}

impl VmFrame {
    fn debugger_frame_id(&self) -> Option<u64> {
        #[cfg(any(debug_assertions, feature = "debugger"))]
        {
            Some(self.id)
        }
        #[cfg(not(any(debug_assertions, feature = "debugger")))]
        {
            None
        }
    }

    fn estimated_stack_bytes(image: &FunctionImage) -> usize {
        let registers = image
            .register_count
            .saturating_mul(std::mem::size_of::<RegisterValue>());
        let bindings = image
            .local_binding_ids
            .len()
            .saturating_mul(std::mem::size_of::<BindingId>() + std::mem::size_of::<usize>() * 2);
        std::mem::size_of::<Self>()
            .saturating_add(registers)
            .saturating_add(bindings)
    }

    fn new(
        heap: &mut Heap,
        image: Rc<FunctionImage>,
        activation: CallActivation,
        function_value: Value,
        arguments: &[Value],
        depth: u32,
        call_depth_limit: u32,
    ) -> Result<Self, InterpreterError> {
        let mut registers = vec![RegisterValue::Uninitialized; image.register_count];
        for index in 0..image.parameter_count {
            let register = image
                .artifact
                .entry_registers
                .get(index)
                .copied()
                .ok_or_else(|| {
                    InterpreterError::InvalidMetadata(
                        "parameter register is missing from entry window".to_owned(),
                    )
                })?;
            write_register_slot(
                &mut registers,
                register,
                RegisterValue::Value(
                    arguments
                        .get(index)
                        .copied()
                        .unwrap_or_else(Value::undefined),
                ),
            )?;
        }
        for (index, capture) in image.captures.iter().enumerate() {
            let register = image
                .artifact
                .entry_registers
                .get(image.parameter_count + index)
                .copied()
                .ok_or_else(|| {
                    InterpreterError::InvalidMetadata(
                        "capture register is missing from entry window".to_owned(),
                    )
                })?;
            let value = match capture.mode {
                CaptureMode::Cell => RegisterValue::Cell(capture.alias_binding),
                CaptureMode::Value => RegisterValue::Value(
                    heap.load_binding(activation.environment(), capture.alias_binding)?,
                ),
            };
            write_register_slot(&mut registers, register, value)?;
        }
        // The activation already roots callee, receiver, arguments and
        // environment, so collecting to reserve this VM-owned scope is safe.
        let root_slot_count = registers
            .len()
            .checked_add(VM_FRAME_REGISTER_ROOT_START)
            .ok_or(HeapError::SizeOverflow)?;
        let root_scope = match heap.open_scope() {
            Ok(scope) => scope,
            Err(HeapError::QuotaExceeded { .. }) => {
                heap.collect()?;
                heap.open_scope()?
            }
            Err(error) => return Err(error.into()),
        };
        // The activation roots callee, receiver, arguments and environment
        // while we reserve the VM frame's persistent register-root slots.
        let root_setup = (|| {
            heap.scope_reserve_root_slots(
                root_scope,
                root_slot_count,
                VM_FRAME_SCRATCH_ROOT_SLOTS,
            )?;
            heap.scope_set_root_environment(
                root_scope,
                VM_FRAME_ENVIRONMENT_ROOT_SLOT,
                activation.environment(),
            )?;
            heap.scope_set_root(root_scope, VM_FRAME_THIS_ROOT_SLOT, activation.this_value())?;
            heap.scope_set_root(root_scope, VM_FRAME_FUNCTION_ROOT_SLOT, function_value)?;
            // scope_reserve_root_slots initializes every fixed slot to EMPTY.
            // Only parameters and value captures are initialized before dispatch;
            // all other registers stay uninitialized until write_register updates
            // their root slot. Avoid clearing every unused register on frame entry.
            let entry_register_count = image.parameter_count + image.captures.len();
            for register in image
                .artifact
                .entry_registers
                .iter()
                .take(entry_register_count)
            {
                let Some(RegisterValue::Value(value)) = registers.get(usize::from(*register))
                else {
                    continue;
                };
                let slot = VM_FRAME_REGISTER_ROOT_START + usize::from(*register);
                heap.scope_set_root(root_scope, slot, *value)?;
            }
            Ok::<(), HeapError>(())
        })();
        if let Err(error) = root_setup {
            let _ = heap.close_scope(root_scope);
            return Err(error.into());
        }
        Ok(Self {
            #[cfg(any(debug_assertions, feature = "debugger"))]
            id: NEXT_VM_FRAME_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(any(debug_assertions, feature = "debugger"))]
            last_offset: None,
            stack_bytes: Self::estimated_stack_bytes(&image),
            image: image.clone(),
            activation,
            registers,
            initialized_bindings: image.var_binding_ids.clone(),
            pc: 0,
            depth,
            call_depth_limit,
            entry_poll: true,
            root_scope,
            pending_call: None,
        })
    }
}

struct PendingCall {
    destination: u16,
    kind: PendingKind,
}

enum PendingKind {
    Call,
    Construct(Value),
}

enum Step {
    Continue {
        next_pc: usize,
        back_edge: bool,
    },
    PushFrame {
        child: Box<VmFrame>,
        pending_kind: PendingKind,
        destination: u16,
    },
    Complete(ExecutionCompletion),
}

fn invoke_registered_host_callback<H: Host + ?Sized>(
    host: &mut H,
    context: &mut HostCallContext<'_>,
    token: HostFunctionToken,
    arguments: &[Value],
) -> Result<HostCallCompletion, HostError> {
    let (function_id, function_name) =
        host.registered_function_frame_info(token)
            .unwrap_or_else(|| {
                (
                    "registered-host-function".to_owned(),
                    "registered host callback".to_owned(),
                )
            });
    let trace = context
        .state
        .push_host_callback_frame(function_id, function_name, context.call_site().cloned())
        .map_err(|_| HostError::CallbackFailed)?;
    let previous_reentrant = context.reentrant_allowed;
    context.reentrant_allowed = host.registered_function_may_reenter(token);
    let result = host.call_registered_with_context(context, token, arguments);
    context.reentrant_allowed = previous_reentrant;
    match result {
        Ok(HostCallCompletion::Throw(_)) | Err(HostError::Throw(_)) => {
            context.state.capture_exception_stack();
        }
        Ok(HostCallCompletion::Normal(_)) | Ok(HostCallCompletion::Interrupted(_)) => {
            context.state.clear_exception_stack();
        }
        Err(_) => {}
    }
    context
        .state
        .pop_frame(trace)
        .map_err(|_| HostError::InvalidCompletion)?;
    result
}

fn invoke_host_capability<H: Host + ?Sized>(
    host: &mut H,
    context: &mut HostCallContext<'_>,
    capability: &str,
    arguments: &[Value],
) -> Result<HostCallCompletion, HostError> {
    let trace = context
        .state
        .push_host_callback_frame(
            format!("host:{capability}"),
            capability.to_owned(),
            context.call_site().cloned(),
        )
        .map_err(|_| HostError::CallbackFailed)?;
    let previous_reentrant = context.reentrant_allowed;
    context.reentrant_allowed = host.capability_may_reenter(capability);
    let result = host.call_with_context(context, capability, arguments);
    context.reentrant_allowed = previous_reentrant;
    match result {
        Ok(HostCallCompletion::Throw(_)) | Err(HostError::Throw(_)) => {
            context.state.capture_exception_stack();
        }
        Ok(HostCallCompletion::Normal(_)) | Ok(HostCallCompletion::Interrupted(_)) => {
            context.state.clear_exception_stack();
        }
        Err(_) => {}
    }
    context
        .state
        .pop_frame(trace)
        .map_err(|_| HostError::InvalidCompletion)?;
    result
}

fn read_register(frame: &VmFrame, register: u16) -> Result<&RegisterValue, InterpreterError> {
    frame
        .registers
        .get(register as usize)
        .ok_or(InterpreterError::InvalidRegister(register))
}

fn read_value(frame: &VmFrame, register: u16) -> Result<Value, InterpreterError> {
    read_value_slot(read_register(frame, register)?)
}

fn read_value_slot(value: &RegisterValue) -> Result<Value, InterpreterError> {
    match value {
        RegisterValue::Value(value) => Ok(*value),
        RegisterValue::Uninitialized => {
            Err(InterpreterError::Runtime(HeapError::UninitializedBinding))
        }
        RegisterValue::Token { .. } | RegisterValue::Cell(_) => {
            Err(InterpreterError::InvalidRegister(u16::MAX))
        }
    }
}

fn read_token(
    frame: &VmFrame,
    register: u16,
    expected: ConstantKind,
) -> Result<&str, InterpreterError> {
    match read_register(frame, register)? {
        RegisterValue::Token { kind, value } if *kind == expected => Ok(value),
        _ => Err(InterpreterError::InvalidRegister(register)),
    }
}

fn write_register(
    heap: &mut Heap,
    frame: &mut VmFrame,
    register: u16,
    value: RegisterValue,
) -> Result<(), InterpreterError> {
    if frame.registers.get(register as usize).is_none() {
        return Err(InterpreterError::InvalidRegister(register));
    }
    let root_slot = VM_FRAME_REGISTER_ROOT_START + register as usize;
    match &value {
        RegisterValue::Value(rooted) => {
            heap.scope_set_root(frame.root_scope, root_slot, *rooted)?;
        }
        RegisterValue::Uninitialized | RegisterValue::Token { .. } | RegisterValue::Cell(_) => {
            heap.scope_clear_root(frame.root_scope, root_slot)?;
        }
    }
    write_register_slot(&mut frame.registers, register, value)
}

fn write_register_slot(
    registers: &mut [RegisterValue],
    register: u16,
    value: RegisterValue,
) -> Result<(), InterpreterError> {
    let slot = registers
        .get_mut(register as usize)
        .ok_or(InterpreterError::InvalidRegister(register))?;
    *slot = value;
    Ok(())
}

fn materialize_constant(
    heap: &mut Heap,
    artifact: &VerifiedArtifact,
    index: u32,
    kind: ConstantKind,
) -> Result<RegisterValue, InterpreterError> {
    let constant = artifact
        .constants
        .get(index as usize)
        .ok_or(InterpreterError::InvalidConstant(index))?;
    match kind {
        ConstantKind::Undefined => Ok(RegisterValue::Value(Value::undefined())),
        ConstantKind::Null => Ok(RegisterValue::Value(Value::null())),
        ConstantKind::Boolean => constant
            .as_bool()
            .map(|value| RegisterValue::Value(Value::boolean(value)))
            .ok_or_else(|| {
                InterpreterError::InvalidMetadata(
                    "Boolean constant must be a JSON boolean".to_owned(),
                )
            }),
        ConstantKind::Number => {
            let value = if let Some(number) = constant.as_f64() {
                number
            } else {
                match constant.as_str() {
                    Some("NaN") => f64::NAN,
                    Some("Infinity") => f64::INFINITY,
                    Some("-Infinity") => f64::NEG_INFINITY,
                    Some("-0") => -0.0,
                    _ => {
                        return Err(InterpreterError::InvalidMetadata(
                            "Number constant has an invalid binary64 payload".to_owned(),
                        ));
                    }
                }
            };
            Ok(RegisterValue::Value(Value::number(value)))
        }
        ConstantKind::String => {
            let text = constant.as_str().ok_or_else(|| {
                InterpreterError::InvalidMetadata(
                    "String constant must be a JSON string".to_owned(),
                )
            })?;
            Ok(RegisterValue::Value(heap.allocate_string(text)?))
        }
        ConstantKind::HostCapability
        | ConstantKind::FunctionId
        | ConstantKind::BindingId
        | ConstantKind::Intrinsic => {
            let value = constant.as_str().ok_or_else(|| {
                InterpreterError::InvalidMetadata(
                    "compiler token constant must be a JSON string".to_owned(),
                )
            })?;
            Ok(RegisterValue::Token {
                kind,
                value: value.to_owned(),
            })
        }
        ConstantKind::Uninitialized => Ok(RegisterValue::Uninitialized),
        ConstantKind::BigInt => Err(InterpreterError::UnsupportedConstant(kind)),
    }
}

fn operation_needs_interrupt(operation: &RegisterOperation) -> bool {
    match operation {
        RegisterOperation::Constant { kind, .. } => {
            matches!(kind, ConstantKind::String | ConstantKind::BigInt)
        }
        RegisterOperation::Unary { operation, .. } => matches!(
            operation,
            UnaryOperation::ToNumber | UnaryOperation::ToString
        ),
        RegisterOperation::Binary { operation, .. } => matches!(
            operation,
            BinaryOperation::Add | BinaryOperation::LessThan | BinaryOperation::GreaterThan,
        ),
        RegisterOperation::Call { .. } => true,
        RegisterOperation::Jump { .. }
        | RegisterOperation::Branch { .. }
        | RegisterOperation::Return { .. }
        | RegisterOperation::Throw { .. } => false,
    }
}

fn js_add(heap: &mut Heap, left: Value, right: Value) -> Result<Value, InterpreterError> {
    Ok(heap.js_add(left, right)?)
}

fn abstract_relational_compare(
    heap: &mut Heap,
    left: Value,
    right: Value,
    greater_than: bool,
) -> Result<bool, InterpreterError> {
    abstract_relational_compare_with_inclusivity(heap, left, right, greater_than, false)
}

fn abstract_relational_compare_inclusive(
    heap: &mut Heap,
    left: Value,
    right: Value,
    greater_than: bool,
    inclusive: bool,
) -> Result<bool, InterpreterError> {
    abstract_relational_compare_with_inclusivity(heap, left, right, greater_than, inclusive)
}

fn abstract_relational_compare_with_inclusivity(
    heap: &mut Heap,
    left: Value,
    right: Value,
    greater_than: bool,
    inclusive: bool,
) -> Result<bool, InterpreterError> {
    let (first, second) = if greater_than {
        (right, left)
    } else {
        (left, right)
    };
    if first.value_type() == ValueType::String && second.value_type() == ValueType::String {
        let ordering = heap.string_utf16(first)?.cmp(heap.string_utf16(second)?);
        return Ok(if inclusive {
            !ordering.is_gt()
        } else {
            ordering.is_lt()
        });
    }
    let first = heap.to_number(first)?;
    let second = heap.to_number(second)?;
    if first.is_nan() || second.is_nan() {
        return Ok(false);
    }
    Ok(if inclusive {
        first <= second
    } else {
        first < second
    })
}

fn to_js_string(heap: &mut Heap, value: Value) -> Result<Value, InterpreterError> {
    if value.value_type() == ValueType::String {
        return Ok(value);
    }
    let units = to_string_units(heap, value)?;
    Ok(heap.allocate_string_utf16(&units)?)
}

fn to_string_units(heap: &Heap, value: Value) -> Result<Vec<u16>, InterpreterError> {
    let string = match value.value_type() {
        ValueType::Undefined => "undefined".to_owned(),
        ValueType::Null => "null".to_owned(),
        ValueType::Boolean => if value.as_boolean() == Some(true) {
            "true"
        } else {
            "false"
        }
        .to_owned(),
        ValueType::Number => format_number(value.as_number().unwrap_or(f64::NAN)),
        ValueType::String => return Ok(heap.string_utf16(value)?.to_vec()),
        ValueType::Object | ValueType::Function => {
            return Err(InterpreterError::Runtime(HeapError::UnsupportedCoercion));
        }
    };
    Ok(string.encode_utf16().collect())
}

fn format_number(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if number == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if number == 0.0 {
        return "0".to_owned();
    }
    number.to_string()
}

#[cfg(test)]
mod native_execution_poll_tests {
    use super::*;

    #[test]
    fn native_execution_frame_rejects_a_function_id_that_disagrees_with_its_root_descriptor() {
        let options = ExecutionOptions::default();
        let mut heap = Heap::new(ogma_runtime::HeapConfig::default()).expect("Runtime heap");
        let native_token = heap
            .enter_native_frame(
                ogma_runtime::NativeFrameDescriptor {
                    function_id: 0x7001,
                    root_slot_count: 0,
                    safepoints: vec![ogma_runtime::NativeSafepointMap {
                        id: 1,
                        live_slots: Vec::new(),
                    }],
                },
                1,
                &[],
            )
            .expect("native root descriptor");
        let mut state = ExecutionState::new(&options).expect("valid options");
        let mut context = HostCallContext {
            heap: &mut heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 1,
            this_value: Value::undefined(),
            module: None,
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: None,
            call_site_cache: OnceCell::new(),
        };

        assert!(
            matches!(
                context.push_native_execution_frame(0x7002, native_token),
                Err(InterpreterError::InvalidExecutionFrame)
            ),
            "a native source map must never be attached to a different OGM-65 root descriptor"
        );
        assert!(
            context.state.call_stack.is_empty(),
            "identity mismatch must be rejected before mutating the shared execution journal"
        );
        drop(context);
        heap.leave_native_frame(native_token)
            .expect("unmatched root descriptor is still cleanly releasable");
    }

    #[test]
    fn native_frame_recovers_nearest_interpreter_caller_for_reentrant_callbacks() {
        let options = ExecutionOptions::default();
        let mut heap = Heap::new(ogma_runtime::HeapConfig::default()).expect("Runtime heap");
        let mut state = ExecutionState::new(&options).expect("valid options");

        state
            .push_frame(ExecutionFrameSnapshot {
                kind: ExecutionFrameKind::Interpreter,
                function_id: "outer_entry".to_owned(),
                function_name: "outer_entry".to_owned(),
                closure_context: None,
                location: None,
            })
            .expect("outer interpreter frame");
        state
            .push_host_callback_frame(
                "host:outer".to_owned(),
                "outer native callback".to_owned(),
                None,
            )
            .expect("outer host callback frame");
        state
            .push_frame(ExecutionFrameSnapshot {
                kind: ExecutionFrameKind::Interpreter,
                function_id: "reentrant_closure".to_owned(),
                function_name: "reentrant_closure".to_owned(),
                closure_context: None,
                location: None,
            })
            .expect("reentrant interpreter frame");
        state
            .push_host_callback_frame(
                "host:inner".to_owned(),
                "inner native callback".to_owned(),
                None,
            )
            .expect("inner host callback frame");

        let context = HostCallContext {
            heap: &mut heap,
            state: &mut state,
            debugger: None,
            options: &options,
            parent_depth: 1,
            this_value: Value::undefined(),
            module: None,
            reentrant_host: None,
            reentrant_allowed: false,
            call_site: None,
            call_site_location: None,
            call_site_cache: OnceCell::new(),
        };

        assert_eq!(
            context.caller_function_id().as_deref(),
            Some("reentrant_closure"),
            "a reentrant native callback must bind its caller to the nearest interpreter activation, not the outer execution entry"
        );
    }

    #[test]
    fn native_work_uses_the_shared_fuel_and_bounds_poll_overshoot() {
        let options = ExecutionOptions {
            instruction_budget: 5,
            interrupt_poll_interval: 2,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options).expect("valid options");

        assert_eq!(state.poll_native_execution(2, true, 2), Ok(None));
        assert_eq!(state.poll_native_execution(2, true, 2), Ok(None));
        assert_eq!(
            state.poll_native_execution(2, true, 2),
            Ok(Some(ExecutionInterruption::FuelExhausted))
        );
        assert_eq!(state.instructions_executed, 6);
        assert_eq!(state.fuel_remaining, 0);
        assert_eq!(state.instructions_executed - options.instruction_budget, 1);
        assert_eq!(
            state.poll(false),
            Some(ExecutionInterruption::FuelExhausted)
        );
    }

    #[test]
    fn exact_fuel_at_function_return_is_not_reported_as_exhaustion() {
        let options = ExecutionOptions {
            instruction_budget: 4,
            interrupt_poll_interval: 2,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options).expect("valid options");

        assert_eq!(state.poll_native_execution(2, true, 2), Ok(None));
        assert_eq!(state.poll_native_execution(2, false, 2), Ok(None));
        assert_eq!(state.fuel_remaining, 0);
        assert_eq!(state.instructions_executed, 4);
    }

    #[test]
    fn exact_fuel_before_a_native_back_edge_interrupts_before_more_work() {
        let options = ExecutionOptions {
            instruction_budget: 4,
            interrupt_poll_interval: 2,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options).expect("valid options");

        assert_eq!(state.poll_native_execution(2, true, 2), Ok(None));
        assert_eq!(
            state.poll_native_execution(2, true, 2),
            Ok(Some(ExecutionInterruption::FuelExhausted))
        );
        assert_eq!(state.instructions_executed, 4);
        assert_eq!(state.fuel_remaining, 0);
    }

    #[test]
    fn native_poll_rejects_a_work_chunk_larger_than_the_configured_window() {
        let options = ExecutionOptions {
            instruction_budget: 10,
            interrupt_poll_interval: 2,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options).expect("valid options");

        assert_eq!(
            state.poll_native_execution(3, true, 2),
            Err(NativeExecutionPollError::WorkWindowExceeded {
                maximum: 2,
                requested: 3
            })
        );
        assert_eq!(state.instructions_executed, 0);
        assert_eq!(state.fuel_remaining, 10);
    }

    #[test]
    fn cancellation_and_deadline_precede_fuel_exhaustion_at_native_polls() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let cancelled_options = ExecutionOptions {
            instruction_budget: 1,
            interrupt_poll_interval: 2,
            cancellation: Some(cancellation),
            ..ExecutionOptions::default()
        };
        let mut cancelled = ExecutionState::new(&cancelled_options).expect("valid options");
        assert_eq!(
            cancelled.poll_native_execution(2, true, 2),
            Ok(Some(ExecutionInterruption::Cancelled))
        );

        let deadline_options = ExecutionOptions {
            instruction_budget: 1,
            interrupt_poll_interval: 2,
            deadline: Some(Instant::now()),
            ..ExecutionOptions::default()
        };
        let mut deadline = ExecutionState::new(&deadline_options).expect("valid options");
        assert_eq!(
            deadline.poll_native_execution(2, true, 2),
            Ok(Some(ExecutionInterruption::DeadlineExceeded))
        );
    }

    #[test]
    fn native_interruption_remains_sticky_across_the_host_callback_return() {
        let options = ExecutionOptions {
            instruction_budget: 1,
            interrupt_poll_interval: 3,
            ..ExecutionOptions::default()
        };
        let mut state = ExecutionState::new(&options).expect("valid options");

        assert_eq!(
            state.poll_native_execution(2, true, 3),
            Ok(Some(ExecutionInterruption::FuelExhausted))
        );
        // Ordinary interval polling would skip at two work units. A native
        // interruption must survive the C callback and be observed immediately.
        assert_eq!(
            state.poll(false),
            Some(ExecutionInterruption::FuelExhausted)
        );
    }
}
