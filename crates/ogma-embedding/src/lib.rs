//! Safe Rust embedding boundary for the production Ogma Runtime.
//!
//! Applications compile source to verified OGMB artifacts with the compiler
//! crate, then load those artifacts here. This crate deliberately does not
//! expose Heap, GC cells, VM frames, object layouts or Rust-ABI function
//! pointers as an embedding contract.

#![deny(missing_docs)]

extern crate self as ogma_embedding;

/// Feature-gated Node package resolution, builtin registry and CommonJS cache primitives.
#[cfg(feature = "node-compat")]
pub use ogma_node_compat as node_compat;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

mod async_tasks;
mod bindings;
mod exports;
mod typed_bindings;
use async_tasks::AsyncTaskRegistry;
pub use async_tasks::{
    AsyncHostCall, AsyncHostCompletion, AsyncHostValue, AsyncTaskAbortHandle, AsyncTaskExecutor,
    AsyncTaskExecutorError, AsyncTaskId, HostTaskFuture,
};
use bindings::RegisteredExportFunction;
pub use bindings::{
    ExportFunctionBinding, ExportModuleDescriptor, export_module_binding_global_name,
};
pub use exports::{
    EXPORT_METADATA_ABI_MAJOR, EXPORT_METADATA_ABI_MINOR, ExportFieldDescriptor,
    ExportFunctionDescriptor, ExportParameterDescriptor, ExportReceiver, ExportRegistrationError,
    ExportTypeDescriptor, ExportValueKind, ExportValueTypeDescriptor, ExportVariantDescriptor,
    ExportedTypeKind, OgmaExport, stable_export_id,
};
pub use ogma_bindgen::{OgmaExport, ogma_export};
pub use typed_bindings::{FromOgmaValue, OgmaType, OgmaValue, ToOgmaValue};

mod jobs;
mod native_provider;
pub use jobs::{JobPumpOutcome, JobPumpReport, JobQueueError, JobQueueState};
use jobs::{JobScheduler, PendingJob};
pub use native_provider::{
    CargoProviderTarget, CargoResolvedGraph, CargoResolvedPackage, MAX_NATIVE_PROVIDER_CLOSURE,
    MAX_NATIVE_PROVIDER_DEPTH, NATIVE_PROVIDER_DESCRIPTOR_VERSION, NativeProviderBuildPlan,
    NativeProviderCargoProvenance, NativeProviderDescriptorV1, NativeProviderError,
    NativeProviderPlanEntry, NativeProviderRegistry, NativeRequirementProviderMapping,
};

pub use ogma_interpreter::{
    CancellationToken, ExecutableFunctionInfo, ExecutableModule, ExecutionCompletion,
    ExecutionFrameKind, ExecutionFrameSnapshot, ExecutionFrameToken, ExecutionInterruption,
    ExecutionPollError, ExecutionReport, Host, HostCallCompletion, HostCallContext, HostCallRoot,
    HostError, InstructionLocation, InterpreterError, ModuleDescriptor, ModuleExport,
    ModuleExportKind, ModuleImport, ModuleImportKind, NoHost, PromiseReaction, ScopedHostValue,
    stable_host_capability_identity,
};

#[cfg(any(debug_assertions, feature = "debugger"))]
pub use ogma_interpreter::{
    Breakpoint, CodeGeneration, DebugSourceFile, DebugValue, DebuggerError, DebuggerEvent,
    DebuggerHandle, DebuggerPort, DebuggerSession, ExceptionEvent, InspectedObject,
    InspectedProperty, NativeDebugBinding, NativeDebugFunction, NativeDebugRange,
    NativeDebugSafepoint, NativeDebugTargetCapabilities, ScopeSnapshot, SourceLocation,
    SourcePosition, StackFrameSnapshot, StoppedEvent, VariableSnapshot,
};
use ogma_interpreter::{ExecutionOptions, ModuleBindingLink};
pub use ogma_runtime::{
    CollectionReport, HeapError, HeapStats, MAX_NATIVE_ROOT_MAP_ENTRIES, MAX_NATIVE_ROOT_SLOTS,
    MAX_NATIVE_SAFEPOINTS, NATIVE_ROOT_PROTOCOL_VERSION, NativeFrameDescriptor,
    NativeFrameSnapshot, NativeFrameToken, NativeSafepointMap, RootSnapshot, Value, ValueType,
};
use ogma_runtime::{
    Heap, HeapConfig, HostFunctionToken, HostHandle, LexicalEnvironment, PropertyDescriptor,
    ScopeToken,
};

static NATIVE_DISPATCH_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();

fn native_dispatch_trace_enabled() -> bool {
    *NATIVE_DISPATCH_TRACE_ENABLED
        .get_or_init(|| std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH_DETAILS").is_some())
}

/// ABI major version implemented by this crate.
pub const ABI_VERSION: u16 = 1;
/// ABI minor version implemented by this crate.
pub const ABI_MINOR: u16 = 8;
/// ABI patch version implemented by this crate.
pub const ABI_PATCH: u16 = 0;

/// Feature bit for opaque generation-checked value handles.
pub const FEATURE_OPAQUE_HANDLES: u64 = 1 << 0;
/// Feature bit for explicit temporary root scopes.
pub const FEATURE_ROOT_SCOPES: u64 = 1 << 1;
/// Feature bit for persistent host roots.
pub const FEATURE_PERSISTENT_HANDLES: u64 = 1 << 2;
/// Feature bit for synchronous host callbacks.
pub const FEATURE_CALLBACKS: u64 = 1 << 3;
/// Feature bit for explicit Normal and Throw completions.
pub const FEATURE_COMPLETIONS: u64 = 1 << 4;
/// Feature bit for precise native shadow-root frames and safepoints.
pub const FEATURE_NATIVE_ROOT_FRAMES: u64 = 1 << 5;
/// Feature bit for reentrant native-to-interpreter Function calls.
pub const FEATURE_EXECUTION_CALLS: u64 = 1 << 6;
/// Feature bit for shared-budget and cancellation polls in generated native code.
pub const FEATURE_NATIVE_EXECUTION_POLLS: u64 = 1 << 7;
/// Feature bit for safe-point debugger polls in debug/development builds.
pub const FEATURE_NATIVE_DEBUGGER_POLLS: u64 = 1 << 8;
/// Feature bit for callback-scoped static named-property reads from native code.
pub const FEATURE_PROPERTY_READS: u64 = 1 << 9;
/// Feature bit for callback-scoped static named-property writes from native code.
pub const FEATURE_PROPERTY_WRITES: u64 = 1 << 10;
/// Feature bit for reentrant native-to-interpreter JavaScript constructor calls.
pub const FEATURE_EXECUTION_CONSTRUCTS: u64 = 1 << 11;
/// Feature bit for statically linked native host-capability calls through the canonical Runtime registry.
pub const FEATURE_HOST_CAPABILITY_CALLS: u64 = 1 << 12;

/// Maximum arity accepted by the first production native F64 profile.
pub const MAX_NATIVE_F64_ARGUMENTS: usize = 16;
/// Maximum deterministic Core IR work units allowed between native budget polls.
pub const MAX_NATIVE_F64_WORK_UNITS: u64 = 64;

/// All production ABI-v1 features implemented by the embedding boundary.
pub const ABI_FEATURES: u64 = FEATURE_OPAQUE_HANDLES
    | FEATURE_ROOT_SCOPES
    | FEATURE_PERSISTENT_HANDLES
    | FEATURE_CALLBACKS
    | FEATURE_COMPLETIONS
    | FEATURE_NATIVE_ROOT_FRAMES
    | FEATURE_EXECUTION_CALLS
    | FEATURE_NATIVE_EXECUTION_POLLS
    | FEATURE_PROPERTY_READS
    | FEATURE_PROPERTY_WRITES
    | FEATURE_EXECUTION_CONSTRUCTS
    | FEATURE_HOST_CAPABILITY_CALLS
    | if cfg!(any(debug_assertions, feature = "debugger")) {
        FEATURE_NATIVE_DEBUGGER_POLLS
    } else {
        0
    };

const DESCRIPTOR_VERSION: u16 = 1;
const MAX_HOST_NAME_BYTES: usize = 128;
const MAX_HOST_ARGUMENTS: usize = 4096;
const MAX_C_CALLBACK_HANDLES: usize = 4096;
/// Maximum UTF-8 byte length of one static property key passed through the native ABI.
pub const MAX_C_PROPERTY_KEY_BYTES: usize = 4096;
const KNOWN_EFFECTS: u32 = EFFECT_MAY_ALLOCATE
    | EFFECT_MAY_GC
    | EFFECT_MAY_THROW
    | EFFECT_MAY_SUSPEND
    | EFFECT_MAY_REENTER;
const COMPLEX_EFFECTS: u32 =
    EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Host-function effect indicating that the callback may allocate.
pub const EFFECT_MAY_ALLOCATE: u32 = 1 << 0;
/// Host-function effect indicating that the callback may trigger collection.
pub const EFFECT_MAY_GC: u32 = 1 << 1;
/// Host-function effect indicating that the callback may throw.
pub const EFFECT_MAY_THROW: u32 = 1 << 2;
/// Host-function effect indicating that the callback may suspend.
pub const EFFECT_MAY_SUSPEND: u32 = 1 << 3;
/// Host-function effect indicating that the callback may re-enter Ogma.
pub const EFFECT_MAY_REENTER: u32 = 1 << 4;

/// Fixed-layout ABI-v1 version descriptor.
///
/// The record is exactly 24 bytes. Future metadata must use a separate
/// size-negotiated descriptor rather than appending fields to this structure.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OgmaAbiVersion {
    /// ABI major version.
    pub major: u16,
    /// ABI minor version.
    pub minor: u16,
    /// ABI patch version.
    pub patch: u16,
    /// Reserved; must be zero.
    pub reserved: u16,
    /// Exact structure size, not caller buffer capacity.
    pub struct_size: u32,
    /// Reserved; must be zero.
    pub reserved2: u32,
    /// Supported feature bitset.
    pub features: u64,
}

impl OgmaAbiVersion {
    /// Returns the version and feature set implemented by this build.
    #[must_use]
    pub const fn current() -> Self {
        Self {
            major: ABI_VERSION,
            minor: ABI_MINOR,
            patch: ABI_PATCH,
            reserved: 0,
            struct_size: std::mem::size_of::<Self>() as u32,
            reserved2: 0,
            features: ABI_FEATURES,
        }
    }
}

/// Stable status values for ABI transport and descriptor validation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OgmaStatus(pub u32);

impl OgmaStatus {
    /// The operation succeeded.
    pub const OK: Self = Self(0);
    /// An argument or output pointer is invalid.
    pub const INVALID_ARGUMENT: Self = Self(1);
    /// The requested ABI version is incompatible.
    pub const INCOMPATIBLE_ABI: Self = Self(2);
    /// A required feature is not supported.
    pub const UNSUPPORTED_FEATURE: Self = Self(3);
    /// The operation was attempted from a non-owner thread.
    pub const WRONG_THREAD: Self = Self(4);
    /// A handle or function slot is stale or belongs to another Runtime.
    pub const STALE_HANDLE: Self = Self(5);
    /// A value does not match the requested type or signature.
    pub const TYPE_MISMATCH: Self = Self(6);
    /// A checked conversion is out of range.
    pub const OUT_OF_RANGE: Self = Self(7);
    /// Re-entrant dispatch is not supported for the requested operation.
    pub const REENTRANCY_LIMIT: Self = Self(8);
    /// A host callback reported a transport failure.
    pub const CALLBACK_ERROR: Self = Self(9);
    /// A callback returned an invalid completion.
    pub const INVALID_COMPLETION: Self = Self(10);
    /// The resource is busy during active execution or dispatch.
    pub const BUSY: Self = Self(11);
    /// A Rust panic was caught at the ABI boundary.
    pub const PANIC: Self = Self(12);
    /// An unexpected internal error occurred.
    pub const INTERNAL_ERROR: Self = Self(13);
}

/// Result of ABI-v1 negotiation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiNegotiationError {
    /// The required major differs or the requested minor is newer.
    IncompatibleVersion,
    /// The consumer requires feature bits not implemented by this Runtime.
    UnsupportedFeatures {
        /// Bitset of required feature flags not provided by the current Runtime.
        missing: u64,
    },
}

/// Negotiates ABI major/minor and required feature bits.
pub fn negotiate_abi(
    required_major: u16,
    minimum_minor: u16,
    required_features: u64,
) -> Result<OgmaAbiVersion, AbiNegotiationError> {
    let version = OgmaAbiVersion::current();
    if required_major != version.major || minimum_minor > version.minor {
        return Err(AbiNegotiationError::IncompatibleVersion);
    }
    let missing = required_features & !version.features;
    if missing != 0 {
        return Err(AbiNegotiationError::UnsupportedFeatures { missing });
    }
    Ok(version)
}

/// Returns the current ABI descriptor through the C-compatible boundary.
#[unsafe(no_mangle)]
pub extern "C" fn ogma_abi_version() -> OgmaAbiVersion {
    OgmaAbiVersion::current()
}

/// Negotiates the production ABI through a C-compatible boundary.
///
/// The output record must be writable and have the exact ABI-v1 layout.
///
/// # Safety
///
/// A non-null out_version must point to writable, aligned storage for one
/// complete OgmaAbiVersion.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_abi_negotiate(
    required_major: u16,
    minimum_minor: u16,
    required_features: u64,
    out_version: *mut OgmaAbiVersion,
) -> OgmaStatus {
    if out_version.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        negotiate_abi(required_major, minimum_minor, required_features)
    })) {
        Ok(Ok(version)) => {
            // SAFETY: guaranteed by the caller contract above.
            unsafe { out_version.write(version) };
            OgmaStatus::OK
        }
        Ok(Err(AbiNegotiationError::IncompatibleVersion)) => OgmaStatus::INCOMPATIBLE_ABI,
        Ok(Err(AbiNegotiationError::UnsupportedFeatures { .. })) => OgmaStatus::UNSUPPORTED_FEATURE,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Performs binary64 addition through a C-compatible primitive ABI.
///
/// # Safety
///
/// out_result must point to writable storage for one f64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_primitive_add_f64(
    left: f64,
    right: f64,
    out_result: *mut f64,
) -> OgmaStatus {
    if out_result.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    match catch_unwind(AssertUnwindSafe(|| left + right)) {
        Ok(value) => {
            // SAFETY: guaranteed by the caller contract above.
            unsafe { out_result.write(value) };
            OgmaStatus::OK
        }
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Validated resource configuration shared by every Runtime created by an Engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineConfig {
    /// Aggregate managed heap quota in bytes.
    pub heap_quota_bytes: usize,
    /// Maximum size of one managed allocation in bytes.
    pub max_allocation_bytes: usize,
    /// Maximum estimated active VM frame/register stack size per Runtime execution.
    pub max_stack_bytes: usize,
    /// Maximum shared interpreter instructions and compiler-accounted native
    /// work units per top-level execution.
    pub instruction_budget: u64,
    /// Maximum nested interpreter/host execution depth.
    pub max_call_depth: u32,
    /// Maximum interpreter dispatches or compiler-accounted native work
    /// units between cooperative cancellation/deadline polls.
    pub interrupt_poll_interval: u32,
    /// Maximum number of verified executable modules retained by one Context.
    pub max_loaded_modules: usize,
    /// Capacity reserved for the host-driven pending-job scheduler.
    ///
    /// M1 synchronous execution does not enqueue jobs. OGM-48 supplies the
    /// queue/pump and consumes this already-validated resource policy.
    pub max_pending_jobs: usize,
    /// Maximum number of callbacks dispatched by one host pump call.
    pub max_jobs_per_pump: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            heap_quota_bytes: 64 * 1024 * 1024,
            max_allocation_bytes: 16 * 1024 * 1024,
            max_stack_bytes: 8 * 1024 * 1024,
            instruction_budget: 1_000_000,
            max_call_depth: 256,
            interrupt_poll_interval: 64,
            max_loaded_modules: 256,
            max_pending_jobs: 1024,
            max_jobs_per_pump: 64,
        }
    }
}

impl EngineConfig {
    /// Validates all resource limits before any Runtime is allocated.
    pub fn validate(&self) -> Result<(), ConfigurationError> {
        if self.heap_quota_bytes == 0 {
            return Err(ConfigurationError::ZeroHeapQuota);
        }
        if self.max_allocation_bytes == 0 || self.max_allocation_bytes > self.heap_quota_bytes {
            return Err(ConfigurationError::InvalidAllocationLimit);
        }
        if self.max_stack_bytes == 0 {
            return Err(ConfigurationError::ZeroStackQuota);
        }
        if self.instruction_budget == 0 {
            return Err(ConfigurationError::ZeroInstructionBudget);
        }
        if self.max_call_depth == 0 {
            return Err(ConfigurationError::ZeroCallDepth);
        }
        if self.interrupt_poll_interval == 0 {
            return Err(ConfigurationError::ZeroPollInterval);
        }
        if self.max_loaded_modules == 0 {
            return Err(ConfigurationError::ZeroLoadedModuleLimit);
        }
        if self.max_loaded_modules > 4096 {
            return Err(ConfigurationError::LoadedModuleLimitTooLarge);
        }
        if self.max_pending_jobs > 1_048_576 {
            return Err(ConfigurationError::PendingJobLimitTooLarge);
        }
        if self.max_jobs_per_pump == 0 || self.max_jobs_per_pump > 1_048_576 {
            return Err(ConfigurationError::InvalidJobPumpBudget);
        }
        Ok(())
    }
}

/// Invalid Engine or per-execution resource configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigurationError {
    /// Heap quota must be positive.
    ZeroHeapQuota,
    /// Maximum allocation must be positive and no greater than the heap quota.
    InvalidAllocationLimit,
    /// Instruction budget must be positive.
    ZeroInstructionBudget,
    /// Call-depth limit must be positive.
    ZeroCallDepth,
    /// Cooperative poll interval must be positive.
    ZeroPollInterval,
    /// Per-Context executable-module capacity must be positive.
    ZeroLoadedModuleLimit,
    /// Per-Context executable-module capacity exceeds 4,096.
    LoadedModuleLimitTooLarge,
    /// Pending-job capacity exceeds the supported configuration ceiling.
    PendingJobLimitTooLarge,
    /// The per-pump job budget must be within 1..=1,048,576.
    InvalidJobPumpBudget,
    /// Stack quota must be positive.
    ZeroStackQuota,
    /// Per-call instruction budget must be positive when supplied.
    InvalidExecutionFuel,
    /// Per-call call-depth limit must be positive when supplied.
    InvalidExecutionCallDepth,
}

/// Immutable Engine configuration and Runtime factory.
#[derive(Clone, Debug)]
pub struct Engine {
    config: EngineConfig,
}

impl Engine {
    /// Creates an Engine after validating its complete resource policy.
    pub fn new(config: EngineConfig) -> Result<Self, ConfigurationError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Returns the validated configuration.
    #[must_use]
    pub const fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Creates a long-lived, Runtime-owning Context for application embedding.
    ///
    /// Unlike Runtime::create_context, the returned value owns both objects
    /// and keeps the Runtime at a stable address for the complete Context
    /// lifetime. It is still owner-thread-only and neither Send nor Sync.
    pub fn create_owned_context(&self) -> Result<OwnedContext, RuntimeError> {
        OwnedContext::new(self)
    }

    /// Creates an independent owner-thread Runtime with its own heap and GC.
    pub fn create_runtime(&self) -> Result<Runtime, RuntimeError> {
        let id = NEXT_RUNTIME_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| RuntimeError::IdentitySpaceExhausted)?;
        let mut heap = Heap::new(HeapConfig::new(
            self.config.heap_quota_bytes,
            self.config.max_allocation_bytes,
        ))
        .map_err(RuntimeError::Heap)?;
        let global_this_value = heap.allocate_object().map_err(RuntimeError::Heap)?;
        let global_this = heap
            .retain_host_value(global_this_value)
            .map_err(RuntimeError::Heap)?;
        Ok(Runtime {
            id,
            owner_thread: thread::current().id(),
            config: self.config.clone(),
            heap,
            global_this,
            abi_runtime: Rc::new(OgmaRuntime::new(id)),
            next_context_id: 1,
            jobs: JobScheduler::default(),
            async_tasks: Rc::new(RefCell::new(AsyncTaskRegistry::new(
                self.config.max_pending_jobs,
            ))),
            module_graph_roots: Vec::new(),
            _thread_affinity: PhantomData,
        })
    }
}

/// Owner-thread Runtime and managed heap.
///
/// Runtime is neither Send nor Sync. Independent instances may live on
/// separate host threads; one instance is never concurrently accessed.
pub struct Runtime {
    id: u64,
    owner_thread: ThreadId,
    config: EngineConfig,
    heap: Heap,
    global_this: HostHandle,
    abi_runtime: Rc<OgmaRuntime>,
    next_context_id: u64,
    jobs: JobScheduler,
    async_tasks: Rc<RefCell<AsyncTaskRegistry>>,
    module_graph_roots: Vec<HostHandle>,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        for (root, accounting, host_functions) in self.async_tasks.borrow_mut().shutdown() {
            let _ = host_functions.cancel_promise_reactions(&mut self.heap);
            let _ = self.heap.release_host_handle(root);
            let _ = self.heap.release_external_memory(accounting);
        }
    }
}

impl Runtime {
    /// Returns the unique identity of this Runtime for diagnostics.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Returns the immutable resource configuration.
    #[must_use]
    pub const fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Returns current managed heap and root accounting.
    #[must_use]
    pub fn heap_stats(&self) -> HeapStats {
        self.heap.stats()
    }

    /// Creates a scoped execution Context borrowing this Runtime.
    ///
    /// The exclusive borrow prevents Runtime destruction or another Context
    /// from being created while this Context is alive.
    pub fn create_context(&mut self) -> Result<Context<'_>, RuntimeError> {
        self.ensure_owner_thread()?;
        for root in self.module_graph_roots.drain(..) {
            self.heap
                .release_host_handle(root)
                .map_err(RuntimeError::Heap)?;
        }
        let context_id = self.next_context_id;
        self.next_context_id = context_id
            .checked_add(1)
            .ok_or(RuntimeError::IdentitySpaceExhausted)?;
        let context_handle = self.abi_runtime.context_handle(context_id);
        let host_functions = HostFunctionRegistry::new(
            Rc::clone(&self.abi_runtime),
            context_handle,
            self.heap.identity(),
        )
        .map_err(RuntimeError::HostRegistry)?;
        host_functions.attach_async_tasks(Rc::downgrade(&self.async_tasks));
        host_functions.set_max_pending_jobs(self.config.max_pending_jobs);
        let mut context = Context {
            runtime: self,
            context_id,
            module: None,
            loaded_modules: Vec::new(),
            module_graph: None,
            host_functions,
            exported_types: Vec::new(),
            exported_modules: Vec::new(),
            registered_export_functions: RefCell::new(Vec::new()),
        };
        context.install_intrinsics()?;
        Ok(context)
    }

    fn ensure_owner_thread(&self) -> Result<(), RuntimeError> {
        if thread::current().id() == self.owner_thread {
            Ok(())
        } else {
            Err(RuntimeError::WrongThread)
        }
    }
}

/// Runtime lifecycle failure.
#[derive(Debug)]
pub enum RuntimeError {
    /// The Runtime was accessed from a non-owner thread.
    WrongThread,
    /// Managed heap initialization failed.
    Heap(HeapError),
    /// Unique Runtime identity space was exhausted.
    IdentitySpaceExhausted,
    /// Host registry initialization failed.
    HostRegistry(HostRegistrationError),
}

/// Per-execution overrides. Unspecified limits inherit Engine configuration.
#[derive(Clone, Debug)]
pub struct ExecutionRequest {
    /// Optional per-call instruction budget override.
    pub instruction_budget: Option<u64>,
    /// Optional per-call stack quota override.
    pub max_stack_bytes: Option<usize>,
    /// Optional per-call nested-call depth override.
    pub max_call_depth: Option<u32>,
    /// Optional thread-safe cancellation token.
    pub cancellation: Option<CancellationToken>,
    /// Optional absolute monotonic deadline.
    pub deadline: Option<Instant>,
    /// Optional relative execution time budget.
    pub time_budget: Option<Duration>,
    /// Host-supplied global object for the invocation.
    pub global_this: Option<Value>,
    /// Whether to include the last instruction's full source/debug metadata
    /// in the returned execution report. Defaults to `true`.
    ///
    /// Set to `false` for hot calls whose host does not consume source locations.
    /// Debugger events and host callback call-site metadata remain available.
    pub capture_last_location: bool,
}

impl Default for ExecutionRequest {
    fn default() -> Self {
        Self {
            instruction_budget: None,
            max_stack_bytes: None,
            max_call_depth: None,
            cancellation: None,
            deadline: None,
            time_budget: None,
            global_this: None,
            capture_last_location: true,
        }
    }
}

impl ExecutionRequest {
    fn options(&self, config: &EngineConfig) -> Result<ExecutionOptions, ConfigurationError> {
        if self.max_stack_bytes == Some(0) {
            return Err(ConfigurationError::ZeroStackQuota);
        }
        if self.instruction_budget == Some(0) {
            return Err(ConfigurationError::InvalidExecutionFuel);
        }
        if self.max_call_depth == Some(0) {
            return Err(ConfigurationError::InvalidExecutionCallDepth);
        }
        Ok(ExecutionOptions {
            instruction_budget: self.instruction_budget.unwrap_or(config.instruction_budget),
            max_call_depth: self.max_call_depth.unwrap_or(config.max_call_depth),
            max_stack_bytes: self.max_stack_bytes.unwrap_or(config.max_stack_bytes),
            interrupt_poll_interval: config.interrupt_poll_interval,
            cancellation: self.cancellation.clone(),
            deadline: self.deadline,
            time_budget: self.time_budget,
            global_this: self.global_this.unwrap_or_else(Value::undefined),
            capture_last_location: self.capture_last_location,
        })
    }
}

/// Stable identity of one verified module retained by a Context.
///
/// IDs are local to their Context, start at 1 and are never reused during that
/// Context's lifetime. Use this token to execute an older loaded module after
/// another module has become the active convenience target.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LoadedModuleId {
    runtime_id: u64,
    context_id: u64,
    sequence: u32,
}

impl LoadedModuleId {
    /// Returns the one-based numeric identity for diagnostics and host maps.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.sequence
    }

    /// Returns the owning Runtime identity.
    #[must_use]
    pub const fn runtime_id(self) -> u64 {
        self.runtime_id
    }

    /// Returns the owning Context identity within the Runtime.
    #[must_use]
    pub const fn context_id(self) -> u64 {
        self.context_id
    }
}

struct LoadedModuleEntry {
    id: LoadedModuleId,
    executable: Rc<ExecutableModule>,
}

/// One module returned by a host-owned source resolver.
#[derive(Clone, Debug)]
pub struct ResolvedModule {
    /// Static module descriptor emitted by ogma-compiler.
    pub descriptor: ModuleDescriptor,
    /// Independently verified OGMB function artifacts belonging to this module.
    pub artifacts: Vec<Vec<u8>>,
}

/// Host-selected module resolution and source loading boundary.
///
/// Ogma passes the referring canonical module ID and the original static
/// specifier unchanged. The host may implement URL maps, virtual filesystems,
/// application bundles or any other policy; the Runtime does not apply
/// Node.js package or filesystem resolution rules.
pub trait ModuleResolver {
    /// Resolves one source specifier to a canonical module ID.
    fn resolve(
        &mut self,
        referrer_module_id: &str,
        specifier: &str,
    ) -> Result<String, ModuleResolverError>;

    /// Loads a previously resolved canonical module ID.
    fn load(&mut self, module_id: &str) -> Result<ResolvedModule, ModuleResolverError>;
}

/// Failure returned by a host module resolver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleResolverError {
    /// Human-readable host resolution or loading failure.
    pub message: String,
}

impl ModuleResolverError {
    /// Creates a resolver failure with an application-owned message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Module graph loading, linking or evaluation failure.
#[derive(Debug)]
pub enum ModuleGraphError {
    /// Host resolver rejected or failed to load a module.
    Resolver(ModuleResolverError),
    /// Static module descriptor is inconsistent or outside the supported subset.
    InvalidDescriptor(String),
    /// A static import could not be linked to an export.
    MissingExport {
        /// Canonical dependency module that did not expose the requested name.
        module_id: String,
        /// Public export name that could not be resolved.
        export_name: String,
    },
    /// Multiple star exports provide the same requested name.
    AmbiguousExport {
        /// Module whose star exports conflict.
        module_id: String,
        /// Public export name provided by multiple dependencies.
        export_name: String,
    },
    /// Namespace imports/exports are not yet representable by the current Runtime object model.
    UnsupportedNamespace {
        /// Module containing the unsupported namespace declaration.
        module_id: String,
    },
    /// The Context has already committed a different module graph.
    GraphAlreadyInstantiated,
    /// The bounded Runtime PromiseJobs queue rejected a newly scheduled reaction.
    Jobs(JobQueueError),
    /// A verified module or Runtime operation failed.
    Interpreter(InterpreterError),
    /// A managed heap operation failed.
    Heap(HeapError),
    /// A Context module registry operation failed.
    Context(ContextError),
}

impl From<ModuleResolverError> for ModuleGraphError {
    fn from(error: ModuleResolverError) -> Self {
        Self::Resolver(error)
    }
}
impl From<JobQueueError> for ModuleGraphError {
    fn from(error: JobQueueError) -> Self {
        Self::Jobs(error)
    }
}
impl From<InterpreterError> for ModuleGraphError {
    fn from(error: InterpreterError) -> Self {
        Self::Interpreter(error)
    }
}
impl From<HeapError> for ModuleGraphError {
    fn from(error: HeapError) -> Self {
        Self::Heap(error)
    }
}
impl From<ContextError> for ModuleGraphError {
    fn from(error: ContextError) -> Self {
        Self::Context(error)
    }
}

/// Observable outcome of one module's evaluation.
#[derive(Clone, Copy, Debug)]
pub enum ModuleEvaluationCompletion {
    /// Module Program completed normally.
    Evaluated,
    /// Module Program threw; the thrown value remains persistently rooted.
    Threw(PersistentHandle),
    /// Module Program was interrupted by a host execution limit.
    Interrupted(ExecutionInterruption),
}

/// One module evaluation result in dependency evaluation order.
#[derive(Clone, Debug)]
pub struct ModuleEvaluationRecord {
    /// Canonical module identity.
    pub module_id: String,
    /// Observable module completion.
    pub completion: ModuleEvaluationCompletion,
    /// Number of VM instructions dispatched by this module Program.
    pub instructions_executed: u64,
}

/// Result of loading/linking/evaluating one statically connected ESM graph.
#[derive(Clone, Debug)]
pub struct ModuleGraphReport {
    /// Canonical root module identity.
    pub entry_module_id: String,
    /// Stable Context-scoped owner for the executable function table.
    pub executable_id: LoadedModuleId,
    /// Canonical module IDs successfully instantiated and linked.
    pub modules_instantiated: Vec<String>,
    /// Modules evaluated during this invocation, in dependency evaluation order.
    pub evaluations: Vec<ModuleEvaluationRecord>,
    /// True when the same graph/module cache was reused by this Context.
    pub reused_module_cache: bool,
    /// First dependency or entry module completion that failed evaluation.
    pub failure: Option<String>,
}

/// State of one cached module instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModuleEvaluationState {
    Linked,
    Evaluating,
    Evaluated,
    Failed,
}

/// One module instance retained by the Context.
struct ModuleInstance {
    descriptor: ModuleDescriptor,
    dependencies: Vec<String>,
    environment: LexicalEnvironment,
    entry_closure: HostHandle,
    state: ModuleEvaluationState,
    failure_module_id: Option<String>,
}

/// One Context-wide module graph and its shared executable function table.
struct ModuleGraphRuntime {
    executable_id: LoadedModuleId,
    modules: HashMap<String, ModuleInstance>,
    resolved_requests: HashMap<(String, String), String>,
}

fn validate_module_descriptor(
    requested_id: &str,
    package: &ResolvedModule,
) -> Result<(), ModuleGraphError> {
    let descriptor = &package.descriptor;
    if descriptor.id != requested_id
        || descriptor.id.is_empty()
        || descriptor.id.len() > 4096
        || descriptor.entry_function.is_empty()
        || descriptor.environment.is_empty()
        || package.artifacts.is_empty()
    {
        return Err(ModuleGraphError::InvalidDescriptor(format!(
            "module descriptor identity, Program entry, environment or artifact list is invalid for {requested_id:?}"
        )));
    }
    let mut import_bindings = std::collections::HashSet::new();
    for import in &descriptor.imports {
        match import.kind {
            ModuleImportKind::SideEffect => {
                if import.local_binding.is_some() || import.imported_name.is_some() {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "side-effect import in {requested_id:?} must not have local or imported binding names"
                    )));
                }
            }
            ModuleImportKind::Default | ModuleImportKind::Named => {
                if import.local_binding.as_deref().is_none_or(str::is_empty)
                    || import.imported_name.as_deref().is_none_or(str::is_empty)
                {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "value import in {requested_id:?} requires local binding and imported name"
                    )));
                }
                let binding = import.local_binding.as_deref().expect("checked above");
                if !import_bindings.insert(binding.to_owned()) {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "duplicate import binding {binding:?} in {requested_id:?}"
                    )));
                }
            }
            ModuleImportKind::Namespace => {
                if import.local_binding.as_deref().is_none_or(str::is_empty)
                    || import.imported_name.is_some()
                {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "namespace import in {requested_id:?} has invalid binding metadata"
                    )));
                }
            }
        }
        if import.specifier.is_empty() || import.specifier.len() > 4096 {
            return Err(ModuleGraphError::InvalidDescriptor(format!(
                "module {requested_id:?} has an empty or oversized import specifier"
            )));
        }
    }

    let mut explicit_exports = std::collections::HashSet::new();
    for export in &descriptor.exports {
        if export.export_name.is_empty() || export.export_name.len() > 512 {
            return Err(ModuleGraphError::InvalidDescriptor(format!(
                "module {requested_id:?} has an empty or oversized export name"
            )));
        }
        match export.kind {
            ModuleExportKind::Local => {
                if export.local_binding.as_deref().is_none_or(str::is_empty)
                    || export.source.is_some()
                    || export.imported_name.is_some()
                {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "local export {:?} in {requested_id:?} has inconsistent metadata",
                        export.export_name
                    )));
                }
                if !explicit_exports.insert(export.export_name.clone()) {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "duplicate explicit export {:?} in {requested_id:?}",
                        export.export_name
                    )));
                }
            }
            ModuleExportKind::ReExport => {
                if export.source.as_deref().is_none_or(str::is_empty)
                    || export.imported_name.as_deref().is_none_or(str::is_empty)
                    || export.local_binding.is_some()
                {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "named re-export {:?} in {requested_id:?} has inconsistent metadata",
                        export.export_name
                    )));
                }
                if !explicit_exports.insert(export.export_name.clone()) {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "duplicate explicit export {:?} in {requested_id:?}",
                        export.export_name
                    )));
                }
            }
            ModuleExportKind::Star => {
                if export.source.as_deref().is_none_or(str::is_empty)
                    || export.imported_name.as_deref().is_none_or(str::is_empty)
                    || export.local_binding.is_some()
                {
                    return Err(ModuleGraphError::InvalidDescriptor(format!(
                        "star export in {requested_id:?} has inconsistent metadata"
                    )));
                }
                if export.export_name != "*" {
                    return Err(ModuleGraphError::UnsupportedNamespace {
                        module_id: requested_id.to_owned(),
                    });
                }
            }
        }
        if let Some(source) = &export.source
            && (source.is_empty() || source.len() > 4096)
        {
            return Err(ModuleGraphError::InvalidDescriptor(format!(
                "module {requested_id:?} has an empty or oversized re-export specifier"
            )));
        }
    }

    let expected_requests = descriptor
        .imports
        .iter()
        .map(|item| item.specifier.clone())
        .chain(
            descriptor
                .exports
                .iter()
                .filter_map(|item| item.source.clone()),
        )
        .collect::<std::collections::HashSet<_>>();
    let mut declared_requests = std::collections::HashSet::new();
    for specifier in &descriptor.requests {
        if specifier.is_empty()
            || specifier.len() > 4096
            || !declared_requests.insert(specifier.clone())
        {
            return Err(ModuleGraphError::InvalidDescriptor(format!(
                "module {requested_id:?} has an empty, oversized or duplicate ordered module request"
            )));
        }
    }
    if declared_requests != expected_requests {
        return Err(ModuleGraphError::InvalidDescriptor(format!(
            "module {requested_id:?} ordered module requests do not match its imports and re-exports"
        )));
    }
    Ok(())
}

fn module_request_specifiers(descriptor: &ModuleDescriptor) -> Vec<String> {
    descriptor.requests.clone()
}

struct DiscoveredModuleGraph {
    modules: HashMap<String, ResolvedModule>,
    resolved_requests: HashMap<(String, String), String>,
}

fn discover_module_graph<R: ModuleResolver>(
    entry_module_id: &str,
    resolver: &mut R,
) -> Result<DiscoveredModuleGraph, ModuleGraphError> {
    let mut packages = HashMap::new();
    let mut resolved_requests = HashMap::<(String, String), String>::new();
    let mut pending = vec![entry_module_id.to_owned()];
    while let Some(module_id) = pending.pop() {
        if packages.contains_key(&module_id) {
            continue;
        }
        let package = resolver.load(&module_id)?;
        validate_module_descriptor(&module_id, &package)?;
        let specifiers = module_request_specifiers(&package.descriptor);
        packages.insert(module_id.clone(), package);

        let mut dependencies = Vec::with_capacity(specifiers.len());
        for specifier in specifiers {
            let dependency_id = match resolved_requests.get(&(module_id.clone(), specifier.clone()))
            {
                Some(id) => id.clone(),
                None => {
                    let id = resolver.resolve(&module_id, &specifier)?;
                    if id.is_empty() || id.len() > 4096 {
                        return Err(ModuleGraphError::InvalidDescriptor(format!(
                            "resolver returned an empty or oversized canonical module ID for {module_id:?} -> {specifier:?}"
                        )));
                    }
                    resolved_requests.insert((module_id.clone(), specifier), id.clone());
                    id
                }
            };
            dependencies.push(dependency_id);
        }
        // Resolve in source order, then reverse only the stack insertion so
        // depth-first discovery and evaluation retain that same order.
        for dependency_id in dependencies.into_iter().rev() {
            if !packages.contains_key(&dependency_id) {
                pending.push(dependency_id);
            }
        }
    }
    Ok(DiscoveredModuleGraph {
        modules: packages,
        resolved_requests,
    })
}

fn resolved_module_dependencies(
    module_id: &str,
    descriptor: &ModuleDescriptor,
    resolved_requests: &HashMap<(String, String), String>,
) -> Vec<String> {
    let mut dependencies = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for specifier in module_request_specifiers(descriptor) {
        if let Some(id) = resolved_requests.get(&(module_id.to_owned(), specifier))
            && seen.insert(id.clone())
        {
            dependencies.push(id.clone());
        }
    }
    dependencies
}

fn resolve_module_export(
    module_id: &str,
    export_name: &str,
    packages: &HashMap<String, ResolvedModule>,
    resolved_requests: &HashMap<(String, String), String>,
    visited: &mut std::collections::HashSet<(String, String)>,
) -> Result<Option<(String, String)>, ModuleGraphError> {
    if export_name == "default" && !visited.insert((module_id.to_owned(), export_name.to_owned())) {
        return Ok(None);
    }
    if export_name != "default" && !visited.insert((module_id.to_owned(), export_name.to_owned())) {
        return Ok(None);
    }
    let package = packages.get(module_id).ok_or_else(|| {
        ModuleGraphError::InvalidDescriptor(format!("missing linked module {module_id:?}"))
    })?;

    let explicit: Vec<_> = package
        .descriptor
        .exports
        .iter()
        .filter(|export| {
            export.export_name == export_name
                && matches!(
                    export.kind,
                    ModuleExportKind::Local | ModuleExportKind::ReExport
                )
        })
        .collect();
    if explicit.len() > 1 {
        return Err(ModuleGraphError::InvalidDescriptor(format!(
            "module {module_id:?} contains duplicate explicit export {export_name:?}"
        )));
    }
    if let Some(export) = explicit.first() {
        return match export.kind {
            ModuleExportKind::Local => Ok(Some((
                module_id.to_owned(),
                export.local_binding.clone().expect("descriptor validated"),
            ))),
            ModuleExportKind::ReExport => {
                let specifier = export.source.as_deref().expect("descriptor validated");
                let dependency = resolved_requests
                    .get(&(module_id.to_owned(), specifier.to_owned()))
                    .ok_or_else(|| {
                        ModuleGraphError::InvalidDescriptor(format!(
                            "re-export {export_name:?} from {module_id:?} was not resolved"
                        ))
                    })?;
                let imported = export
                    .imported_name
                    .as_deref()
                    .expect("descriptor validated");
                resolve_module_export(dependency, imported, packages, resolved_requests, visited)
            }
            ModuleExportKind::Star => unreachable!("star exports are not explicit"),
        };
    }

    if export_name == "default" {
        return Ok(None);
    }
    let mut matches = Vec::new();
    for export in package
        .descriptor
        .exports
        .iter()
        .filter(|export| export.kind == ModuleExportKind::Star && export.export_name == "*")
    {
        let specifier = export.source.as_deref().expect("descriptor validated");
        let Some(dependency) = resolved_requests.get(&(module_id.to_owned(), specifier.to_owned()))
        else {
            continue;
        };
        if let Some(target) = resolve_module_export(
            dependency,
            export_name,
            packages,
            resolved_requests,
            visited,
        )? && !matches.contains(&target)
        {
            matches.push(target);
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(ModuleGraphError::AmbiguousExport {
            module_id: module_id.to_owned(),
            export_name: export_name.to_owned(),
        }),
    }
}

fn resolve_graph_export(
    module_id: &str,
    export_name: &str,
    modules: &HashMap<String, ModuleInstance>,
    resolved_requests: &HashMap<(String, String), String>,
    visited: &mut std::collections::HashSet<(String, String)>,
) -> Result<Option<(String, String)>, ModuleGraphError> {
    if !visited.insert((module_id.to_owned(), export_name.to_owned())) {
        return Ok(None);
    }
    let instance = modules.get(module_id).ok_or_else(|| {
        ModuleGraphError::InvalidDescriptor(format!("missing linked module {module_id:?}"))
    })?;

    let explicit: Vec<_> = instance
        .descriptor
        .exports
        .iter()
        .filter(|export| {
            export.export_name == export_name
                && matches!(
                    export.kind,
                    ModuleExportKind::Local | ModuleExportKind::ReExport
                )
        })
        .collect();
    if explicit.len() > 1 {
        return Err(ModuleGraphError::InvalidDescriptor(format!(
            "module {module_id:?} contains duplicate explicit export {export_name:?}"
        )));
    }
    if let Some(export) = explicit.first() {
        return match export.kind {
            ModuleExportKind::Local => Ok(Some((
                module_id.to_owned(),
                export.local_binding.clone().expect("descriptor validated"),
            ))),
            ModuleExportKind::ReExport => {
                let specifier = export.source.as_deref().expect("descriptor validated");
                let dependency = resolved_requests
                    .get(&(module_id.to_owned(), specifier.to_owned()))
                    .ok_or_else(|| {
                        ModuleGraphError::InvalidDescriptor(format!(
                            "re-export {export_name:?} from {module_id:?} was not resolved"
                        ))
                    })?;
                let imported = export
                    .imported_name
                    .as_deref()
                    .expect("descriptor validated");
                resolve_graph_export(dependency, imported, modules, resolved_requests, visited)
            }
            ModuleExportKind::Star => unreachable!("star exports are handled below"),
        };
    }

    if export_name == "default" {
        return Ok(None);
    }
    let stars: Vec<_> = instance
        .descriptor
        .exports
        .iter()
        .filter(|export| export.kind == ModuleExportKind::Star && export.export_name == "*")
        .collect();
    let mut matches = Vec::new();
    for export in stars {
        let specifier = export.source.as_deref().expect("descriptor validated");
        let Some(dependency) = resolved_requests.get(&(module_id.to_owned(), specifier.to_owned()))
        else {
            continue;
        };
        let mut branch_visited = visited.clone();
        if let Some(target) = resolve_graph_export(
            dependency,
            export_name,
            modules,
            resolved_requests,
            &mut branch_visited,
        )? && !matches.contains(&target)
        {
            matches.push(target);
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(ModuleGraphError::AmbiguousExport {
            module_id: module_id.to_owned(),
            export_name: export_name.to_owned(),
        }),
    }
}

fn evaluate_module_recursive(
    executable: &ExecutableModule,
    heap: &mut Heap,
    host: &mut HostFunctionRegistry,
    graph: &mut ModuleGraphRuntime,
    module_id: &str,
    options: &ExecutionOptions,
    records: &mut Vec<ModuleEvaluationRecord>,
) -> Result<Option<String>, ModuleGraphError> {
    let (state, dependencies, cached_failure) = {
        let instance = graph.modules.get(module_id).ok_or_else(|| {
            ModuleGraphError::InvalidDescriptor(format!("missing module instance {module_id:?}"))
        })?;
        (
            instance.state,
            instance.dependencies.clone(),
            instance.failure_module_id.clone(),
        )
    };
    match state {
        ModuleEvaluationState::Evaluated => return Ok(None),
        ModuleEvaluationState::Evaluating => return Ok(None), // Supported ESM cycle back-edge.
        ModuleEvaluationState::Failed => {
            return Ok(cached_failure.or_else(|| Some(module_id.to_owned())));
        }
        ModuleEvaluationState::Linked => {}
    }
    graph
        .modules
        .get_mut(module_id)
        .expect("validated above")
        .state = ModuleEvaluationState::Evaluating;

    let result = (|| -> Result<Option<String>, ModuleGraphError> {
        for dependency in dependencies {
            if let Some(failed_module) = evaluate_module_recursive(
                executable,
                heap,
                host,
                graph,
                &dependency,
                options,
                records,
            )? {
                let instance = graph
                    .modules
                    .get_mut(module_id)
                    .expect("module remains cached");
                instance.state = ModuleEvaluationState::Failed;
                instance.failure_module_id = Some(failed_module.clone());
                return Ok(Some(failed_module));
            }
        }

        let (entry_function, environment, entry_closure) = {
            let instance = graph.modules.get(module_id).expect("module remains cached");
            (
                instance.descriptor.entry_function.clone(),
                instance.environment,
                instance.entry_closure,
            )
        };
        let callee = heap.resolve_host_handle(entry_closure)?;
        let report = executable.execute_in_environment(
            heap,
            &entry_function,
            callee,
            environment,
            host,
            options.clone(),
        )?;
        match report.completion {
            ExecutionCompletion::Return(_) => {
                graph
                    .modules
                    .get_mut(module_id)
                    .expect("module remains cached")
                    .state = ModuleEvaluationState::Evaluated;
                records.push(ModuleEvaluationRecord {
                    module_id: module_id.to_owned(),
                    completion: ModuleEvaluationCompletion::Evaluated,
                    instructions_executed: report.instructions_executed,
                });
                Ok(None)
            }
            ExecutionCompletion::Throw(value) => {
                let report_root = heap.retain_host_value(value)?;
                let instance = graph
                    .modules
                    .get_mut(module_id)
                    .expect("module remains cached");
                instance.state = ModuleEvaluationState::Failed;
                instance.failure_module_id = Some(module_id.to_owned());
                records.push(ModuleEvaluationRecord {
                    module_id: module_id.to_owned(),
                    completion: ModuleEvaluationCompletion::Threw(PersistentHandle(report_root)),
                    instructions_executed: report.instructions_executed,
                });
                Ok(Some(module_id.to_owned()))
            }
            ExecutionCompletion::Interrupted(reason) => {
                let instance = graph
                    .modules
                    .get_mut(module_id)
                    .expect("module remains cached");
                instance.state = ModuleEvaluationState::Failed;
                instance.failure_module_id = Some(module_id.to_owned());
                records.push(ModuleEvaluationRecord {
                    module_id: module_id.to_owned(),
                    completion: ModuleEvaluationCompletion::Interrupted(reason),
                    instructions_executed: report.instructions_executed,
                });
                Ok(Some(module_id.to_owned()))
            }
        }
    })();

    if result.is_err() {
        // A hard Runtime/Interpreter failure is cached as an evaluation failure.
        // Retrying a partially executed Program would repeat its side effects,
        // while leaving Evaluating behind would make future calls look like
        // successful cycle back-edges.
        let instance = graph
            .modules
            .get_mut(module_id)
            .expect("module remains cached");
        instance.state = ModuleEvaluationState::Failed;
        instance.failure_module_id = Some(module_id.to_owned());
    }
    result
}
/// A long-lived Context which owns and pins its Runtime.
///
/// This is the convenient application-embedding form for consumers that keep
/// one scripting Context alive across many frames. It is owner-thread-only.
/// The Context is destroyed before its pinned Runtime; callers should use the
/// normal persistent-handle APIs for values that must outlive an execution.
pub struct OwnedContext {
    context: ManuallyDrop<Context<'static>>,
    runtime: Pin<Box<Runtime>>,
}

impl OwnedContext {
    /// Creates a fresh Runtime, pins it, and creates its Context.
    pub fn new(engine: &Engine) -> Result<Self, RuntimeError> {
        let mut runtime = Box::pin(engine.create_runtime()?);
        // SAFETY: runtime is pinned in a Box before the Context borrows it.
        // The Box allocation is never moved or replaced while OwnedContext
        // exists. The Context<'static> lifetime is confined to this wrapper
        // and is never returned independently.
        let context = unsafe { runtime.as_mut().get_unchecked_mut().create_context()? };
        // SAFETY: the borrowed Runtime is owned by this wrapper and its stable
        // address is retained in runtime. Drop explicitly destroys Context
        // before Runtime, so the extended lifetime cannot outlive its referent.
        let context = unsafe { std::mem::transmute::<Context<'_>, Context<'static>>(context) };
        Ok(Self {
            context: ManuallyDrop::new(context),
            runtime,
        })
    }

    /// Returns the identity of the owned Runtime.
    #[must_use]
    pub fn runtime_id(&self) -> u64 {
        self.runtime.id()
    }
}

impl Deref for OwnedContext {
    type Target = Context<'static>;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

impl DerefMut for OwnedContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.context
    }
}

impl Drop for OwnedContext {
    fn drop(&mut self) {
        // SAFETY: Context borrows the Runtime stored in self.runtime.
        // It must be destroyed here before the Runtime field is dropped.
        unsafe { ManuallyDrop::drop(&mut self.context) };
    }
}

/// A loaded execution Context borrowing one Runtime.
///
/// Module metadata, host-function registration and capabilities are scoped to
/// this Context. The most recently loaded module is the direct execution target;
/// all verified modules remain registered as callback owners until the Context
/// is dropped. Managed values remain owned by the parent Runtime.
pub struct Context<'runtime> {
    runtime: &'runtime mut Runtime,
    context_id: u64,
    module: Option<Rc<ExecutableModule>>,
    loaded_modules: Vec<LoadedModuleEntry>,
    module_graph: Option<ModuleGraphRuntime>,
    host_functions: HostFunctionRegistry,
    exported_types: Vec<&'static ExportTypeDescriptor>,
    exported_modules: Vec<&'static ExportModuleDescriptor>,
    registered_export_functions: RefCell<Vec<RegisteredExportFunction>>,
}

fn poll_builtin_work(
    context: &mut HostCallContext<'_>,
    completed_work_units: u64,
    will_continue: bool,
) -> Result<Option<HostCallCompletion>, HostError> {
    context
        .poll_execution_work(completed_work_units, will_continue)
        .map(|interruption| interruption.map(HostCallCompletion::Interrupted))
        .map_err(|_| HostError::CallbackFailed)
}

fn set_receiver(context: &mut HostCallContext<'_>) -> Result<(Value, Value, u32), HostError> {
    let receiver = context.this_value();
    if receiver.value_type() != ValueType::Object {
        return Err(context.type_error("Set method called on incompatible receiver"));
    }
    let values = context
        .read_property(receiver, "__ogma_set_values")
        .map_err(HostError::Runtime)?;
    if values.value_type() != ValueType::Object {
        return Err(context.type_error("Set method called on incompatible receiver"));
    }
    let length = context.array_length(values).map_err(HostError::Runtime)?;
    Ok((receiver, values, length))
}

impl Context<'_> {
    fn create_builtin_function<F>(
        &mut self,
        function_id: u64,
        name: &'static str,
        callback: F,
    ) -> Result<HostHandle, RuntimeError>
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        let slot = self
            .host_functions
            .register(HostFunctionDescriptor::new(function_id, name), callback)
            .map_err(RuntimeError::HostRegistry)?;
        let token = self
            .host_functions
            .token_for_slot(slot)
            .map_err(RuntimeError::HostRegistry)?;
        self.runtime
            .heap
            .create_host_function(token)
            .map_err(RuntimeError::Heap)
    }

    fn install_host_function_property(
        &mut self,
        target: Value,
        property: &str,
        function: HostHandle,
    ) -> Result<(), RuntimeError> {
        let result = (|| {
            let value = self
                .runtime
                .heap
                .resolve_host_handle(function)
                .map_err(RuntimeError::Heap)?;
            let key = self
                .runtime
                .heap
                .intern_property_key(property)
                .map_err(RuntimeError::Heap)?;
            self.runtime
                .heap
                .set_property_or_throw(target, key, value)
                .map_err(RuntimeError::Heap)
        })();
        let cleanup = self
            .runtime
            .heap
            .release_host_handle(function)
            .map_err(RuntimeError::Heap);
        result.and(cleanup)
    }

    fn install_intrinsics(&mut self) -> Result<(), RuntimeError> {
        let global = self
            .runtime
            .heap
            .resolve_host_handle(self.runtime.global_this)
            .map_err(RuntimeError::Heap)?;

        let set_prototype = self
            .runtime
            .heap
            .allocate_object()
            .map_err(RuntimeError::Heap)?;
        let set_prototype_root = self
            .runtime
            .heap
            .retain_host_value(set_prototype)
            .map_err(RuntimeError::Heap)?;

        let set_constructor =
            self.create_builtin_function(0x1001, "Set", |context, _arguments| {
                let receiver = context.this_value();
                if receiver.value_type() != ValueType::Object {
                    return Err(context.type_error("Constructor Set requires 'new'"));
                }
                let values = context.create_array().map_err(HostError::Runtime)?;
                let root = context.retain_value(values).map_err(HostError::Runtime)?;
                let result = (|| {
                    context
                        .write_property(receiver, "__ogma_set_values", values)
                        .map_err(HostError::Runtime)?;
                    context
                        .write_property(receiver, "size", Value::number(0.0))
                        .map_err(HostError::Runtime)?;
                    Ok(HostCallCompletion::Normal(Value::undefined()))
                })();
                let cleanup = context.release_root(root).map_err(HostError::Runtime);
                match (result, cleanup) {
                    (Ok(value), Ok(())) => Ok(value),
                    (Err(error), _) => Err(error),
                    (Ok(_), Err(error)) => Err(error),
                }
            })?;
        let constructor_value = self
            .runtime
            .heap
            .resolve_host_handle(set_constructor)
            .map_err(RuntimeError::Heap)?;
        let constructor_result = (|| {
            let prototype_key = self
                .runtime
                .heap
                .intern_property_key("prototype")
                .map_err(RuntimeError::Heap)?;
            self.runtime
                .heap
                .set_property_or_throw(constructor_value, prototype_key, set_prototype)
                .map_err(RuntimeError::Heap)?;
            let constructor_key = self
                .runtime
                .heap
                .intern_property_key("constructor")
                .map_err(RuntimeError::Heap)?;
            self.runtime
                .heap
                .set_property_or_throw(set_prototype, constructor_key, constructor_value)
                .map_err(RuntimeError::Heap)?;
            let global_set_key = self
                .runtime
                .heap
                .intern_property_key("Set")
                .map_err(RuntimeError::Heap)?;
            self.runtime
                .heap
                .set_property_or_throw(global, global_set_key, constructor_value)
                .map_err(RuntimeError::Heap)
        })();
        let constructor_cleanup = self
            .runtime
            .heap
            .release_host_handle(set_constructor)
            .map_err(RuntimeError::Heap);
        constructor_result.and(constructor_cleanup)?;

        let add =
            self.create_builtin_function(0x1002, "Set.prototype.add", |context, arguments| {
                let (receiver, values, length) = set_receiver(context)?;
                let value = arguments.first().copied().unwrap_or_else(Value::undefined);
                for index in 0..length {
                    let existing = context
                        .read_array_element(values, index)
                        .map_err(HostError::Runtime)?;
                    let found = context
                        .same_value_zero(existing, value)
                        .map_err(HostError::Runtime)?;
                    if let Some(interrupted) = poll_builtin_work(context, 1, !found)? {
                        return Ok(interrupted);
                    }
                    if found {
                        return Ok(HostCallCompletion::Normal(receiver));
                    }
                }
                if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                    return Ok(interrupted);
                }
                context
                    .push_array(values, value)
                    .map_err(HostError::Runtime)?;
                context
                    .write_property(receiver, "size", Value::number(f64::from(length + 1)))
                    .map_err(HostError::Runtime)?;
                if let Some(interrupted) = poll_builtin_work(context, 1, false)? {
                    return Ok(interrupted);
                }
                Ok(HostCallCompletion::Normal(receiver))
            })?;
        self.install_host_function_property(set_prototype, "add", add)?;

        let has =
            self.create_builtin_function(0x1003, "Set.prototype.has", |context, arguments| {
                let (_receiver, values, length) = set_receiver(context)?;
                let value = arguments.first().copied().unwrap_or_else(Value::undefined);
                for index in 0..length {
                    let existing = context
                        .read_array_element(values, index)
                        .map_err(HostError::Runtime)?;
                    let found = context
                        .same_value_zero(existing, value)
                        .map_err(HostError::Runtime)?;
                    if let Some(interrupted) =
                        poll_builtin_work(context, 1, !found && index + 1 < length)?
                    {
                        return Ok(interrupted);
                    }
                    if found {
                        return Ok(HostCallCompletion::Normal(Value::boolean(true)));
                    }
                }
                Ok(HostCallCompletion::Normal(Value::boolean(false)))
            })?;
        self.install_host_function_property(set_prototype, "has", has)?;

        let delete =
            self.create_builtin_function(0x1004, "Set.prototype.delete", |context, arguments| {
                let (receiver, values, length) = set_receiver(context)?;
                let value = arguments.first().copied().unwrap_or_else(Value::undefined);
                let replacement = context.create_array().map_err(HostError::Runtime)?;
                let root = context
                    .retain_value(replacement)
                    .map_err(HostError::Runtime)?;
                let result = (|| {
                    let mut removed = false;
                    let mut next_index = 0;
                    for index in 0..length {
                        let existing = context
                            .read_array_element(values, index)
                            .map_err(HostError::Runtime)?;
                        if !removed
                            && context
                                .same_value_zero(existing, value)
                                .map_err(HostError::Runtime)?
                        {
                            removed = true;
                        } else {
                            if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                                return Ok(interrupted);
                            }
                            context
                                .write_array_element(replacement, next_index, existing)
                                .map_err(HostError::Runtime)?;
                            next_index += 1;
                        }
                        if let Some(interrupted) = poll_builtin_work(context, 1, true)? {
                            return Ok(interrupted);
                        }
                    }
                    if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                        return Ok(interrupted);
                    }
                    context
                        .write_property(receiver, "__ogma_set_values", replacement)
                        .map_err(HostError::Runtime)?;
                    context
                        .write_property(receiver, "size", Value::number(f64::from(next_index)))
                        .map_err(HostError::Runtime)?;
                    if let Some(interrupted) = poll_builtin_work(context, 1, false)? {
                        return Ok(interrupted);
                    }
                    Ok(HostCallCompletion::Normal(Value::boolean(removed)))
                })();
                let cleanup = context.release_root(root).map_err(HostError::Runtime);
                match (result, cleanup) {
                    (Ok(value), Ok(())) => Ok(value),
                    (Err(error), _) => Err(error),
                    (Ok(_), Err(error)) => Err(error),
                }
            })?;
        self.install_host_function_property(set_prototype, "delete", delete)?;

        let clear =
            self.create_builtin_function(0x1005, "Set.prototype.clear", |context, _arguments| {
                let (receiver, _values, _length) = set_receiver(context)?;
                if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                    return Ok(interrupted);
                }
                let replacement = context.create_array().map_err(HostError::Runtime)?;
                let root = context
                    .retain_value(replacement)
                    .map_err(HostError::Runtime)?;
                let result = (|| {
                    context
                        .write_property(receiver, "__ogma_set_values", replacement)
                        .map_err(HostError::Runtime)?;
                    context
                        .write_property(receiver, "size", Value::number(0.0))
                        .map_err(HostError::Runtime)?;
                    if let Some(interrupted) = poll_builtin_work(context, 1, false)? {
                        return Ok(interrupted);
                    }
                    Ok(HostCallCompletion::Normal(Value::undefined()))
                })();
                let cleanup = context.release_root(root).map_err(HostError::Runtime);
                match (result, cleanup) {
                    (Ok(value), Ok(())) => Ok(value),
                    (Err(error), _) => Err(error),
                    (Ok(_), Err(error)) => Err(error),
                }
            })?;
        self.install_host_function_property(set_prototype, "clear", clear)?;

        let number = self.create_builtin_function(0x1010, "Number", |context, arguments| {
            let input = arguments.first().copied().unwrap_or(Value::number(0.0));
            let value = context.to_number(input).map_err(HostError::Runtime)?;
            Ok(HostCallCompletion::Normal(Value::number(value)))
        })?;
        self.install_host_function_property(global, "Number", number)?;

        let math = self
            .runtime
            .heap
            .allocate_object()
            .map_err(RuntimeError::Heap)?;
        let math_root = self
            .runtime
            .heap
            .retain_host_value(math)
            .map_err(RuntimeError::Heap)?;
        let min = self.create_builtin_function(0x1020, "Math.min", |context, arguments| {
            let mut result = f64::INFINITY;
            for (index, argument) in arguments.iter().enumerate() {
                if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                    return Ok(interrupted);
                }
                let value = context.to_number(*argument).map_err(HostError::Runtime)?;
                if value.is_nan() {
                    if let Some(interrupted) = poll_builtin_work(context, 1, false)? {
                        return Ok(interrupted);
                    }
                    return Ok(HostCallCompletion::Normal(Value::number(f64::NAN)));
                }
                result = result.min(value);
                if let Some(interrupted) =
                    poll_builtin_work(context, 1, index + 1 < arguments.len())?
                {
                    return Ok(interrupted);
                }
            }
            Ok(HostCallCompletion::Normal(Value::number(result)))
        })?;
        self.install_host_function_property(math, "min", min)?;
        let max = self.create_builtin_function(0x1021, "Math.max", |context, arguments| {
            let mut result = f64::NEG_INFINITY;
            for (index, argument) in arguments.iter().enumerate() {
                if let Some(interrupted) = poll_builtin_work(context, 0, true)? {
                    return Ok(interrupted);
                }
                let value = context.to_number(*argument).map_err(HostError::Runtime)?;
                if value.is_nan() {
                    if let Some(interrupted) = poll_builtin_work(context, 1, false)? {
                        return Ok(interrupted);
                    }
                    return Ok(HostCallCompletion::Normal(Value::number(f64::NAN)));
                }
                result = result.max(value);
                if let Some(interrupted) =
                    poll_builtin_work(context, 1, index + 1 < arguments.len())?
                {
                    return Ok(interrupted);
                }
            }
            Ok(HostCallCompletion::Normal(Value::number(result)))
        })?;
        self.install_host_function_property(math, "max", max)?;

        let math_key = self
            .runtime
            .heap
            .intern_property_key("Math")
            .map_err(RuntimeError::Heap)?;
        let math_result = self
            .runtime
            .heap
            .set_property_or_throw(global, math_key, math)
            .map_err(RuntimeError::Heap);
        let math_cleanup = self
            .runtime
            .heap
            .release_host_handle(math_root)
            .map_err(RuntimeError::Heap);
        math_result.and(math_cleanup)?;

        self.runtime
            .heap
            .release_host_handle(set_prototype_root)
            .map_err(RuntimeError::Heap)?;
        Ok(())
    }

    /// Loads and verifies another OGMB module into this Context.
    ///
    /// The most recently loaded module becomes the direct execution target.
    /// Previously loaded modules remain registered as owners for queued
    /// callbacks, up to EngineConfig.max_loaded_modules, until this Context
    /// is dropped. Pending jobs retain their own module owner after that.
    pub fn load_module<I, B>(&mut self, artifacts: I) -> Result<(), InterpreterError>
    where
        I: IntoIterator<Item = B>,
        B: AsRef<[u8]>,
    {
        self.load_module_with_id(artifacts).map(|_| ())
    }

    /// Loads a verified module and returns its stable Runtime/Context-scoped identity.
    ///
    /// The module becomes the active target for `execute()` and remains
    /// addressable through `execute_in_module()` after later modules are
    /// loaded. The registry is bounded by EngineConfig.max_loaded_modules.
    pub fn load_module_with_id<I, B>(
        &mut self,
        artifacts: I,
    ) -> Result<LoadedModuleId, InterpreterError>
    where
        I: IntoIterator<Item = B>,
        B: AsRef<[u8]>,
    {
        let limit = self.runtime.config.max_loaded_modules;
        if self.loaded_modules.len() >= limit {
            return Err(InterpreterError::ModuleLimitExceeded { limit });
        }
        self.loaded_modules
            .try_reserve(1)
            .map_err(|_| InterpreterError::Runtime(HeapError::AllocationFailed))?;
        let numeric_id = u32::try_from(self.loaded_modules.len() + 1)
            .map_err(|_| InterpreterError::ModuleLimitExceeded { limit })?;
        let id = LoadedModuleId {
            runtime_id: self.runtime.id,
            context_id: self.context_id,
            sequence: numeric_id,
        };
        let module = Rc::new(ExecutableModule::load(artifacts)?);
        self.host_functions
            .register_module_owner(Rc::clone(&module))
            .map_err(InterpreterError::Runtime)?;
        self.module = Some(Rc::clone(&module));
        self.loaded_modules.push(LoadedModuleEntry {
            id,
            executable: module,
        });
        Ok(id)
    }

    /// Returns the number of verified modules retained by this Context.
    #[must_use]
    pub fn loaded_module_count(&self) -> usize {
        self.loaded_modules.len()
    }

    /// Returns the identity of the most recently loaded module, if any.
    #[must_use]
    pub fn latest_loaded_module_id(&self) -> Option<LoadedModuleId> {
        self.loaded_modules.last().map(|entry| entry.id)
    }

    fn execution_options(
        &self,
        request: &ExecutionRequest,
    ) -> Result<ExecutionOptions, ContextError> {
        let mut options = request
            .options(&self.runtime.config)
            .map_err(ContextError::Configuration)?;
        options.global_this = match request.global_this {
            Some(value) => value,
            None => self
                .runtime
                .heap
                .resolve_host_handle(self.runtime.global_this)
                .map_err(ContextError::Heap)?,
        };
        Ok(options)
    }

    fn loaded_module_entry(
        &self,
        module_id: LoadedModuleId,
    ) -> Result<&LoadedModuleEntry, ContextError> {
        self.loaded_modules
            .iter()
            .find(|entry| entry.id == module_id)
            .ok_or(ContextError::LoadedModuleNotFound(module_id))
    }

    /// Returns the number of verified functions in a retained module.
    pub fn function_count_in_module(
        &self,
        module_id: LoadedModuleId,
    ) -> Result<usize, ContextError> {
        Ok(self
            .loaded_module_entry(module_id)?
            .executable
            .function_count())
    }

    /// Lists verified functions in any retained module in deterministic stable-ID order.
    ///
    /// Use the returned function ID with execute_in_module(); names are descriptive only.
    pub fn functions_in_module(
        &self,
        module_id: LoadedModuleId,
    ) -> Result<Vec<ExecutableFunctionInfo>, ContextError> {
        Ok(self.loaded_module_entry(module_id)?.executable.functions())
    }

    /// Returns the number of verified functions in the active module.
    #[must_use]
    pub fn function_count(&self) -> usize {
        self.module
            .as_ref()
            .map_or(0, |module| module.function_count())
    }

    /// Lists the verified functions in deterministic stable-ID order.
    ///
    /// The returned source-level names are descriptive only; use each
    /// `ExecutableFunctionInfo.id` as the entry identifier for execution.
    pub fn functions(&self) -> Result<Vec<ExecutableFunctionInfo>, ContextError> {
        self.module
            .as_ref()
            .map(|module| module.functions())
            .ok_or(ContextError::ModuleNotLoaded)
    }

    /// Sets the capability bitset granted to host functions in this Context.
    pub fn set_capabilities(&self, capabilities: u64) {
        self.host_functions.set_capabilities(capabilities);
    }

    /// Returns a cloneable owner-thread host registry for nested callbacks.
    #[must_use]
    pub fn host_function_registry(&self) -> HostFunctionRegistry {
        self.host_functions.clone()
    }

    /// Registers a generic Rust host function.
    pub fn register_host_function<F>(
        &self,
        descriptor: HostFunctionDescriptor,
        callback: F,
    ) -> Result<HostFunctionSlot, HostRegistrationError>
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.host_functions.register(descriptor, callback)
    }

    /// Registers a statically linked pure F64 native entry for transparent VM dispatch.
    pub fn register_native_f64_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&[f64]) -> f64 + 'static,
    {
        self.host_functions
            .register_native_f64_function(descriptor, callback)
    }

    /// Registers a generated F64 native entry that polls the shared Runtime from inside code.
    pub fn register_native_f64_polling_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&mut NativeF64ExecutionContext, &[f64]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.host_functions
            .register_native_f64_polling_function(descriptor, callback)
    }

    /// Registers a version-2 native F64 entry with explicit OGM-65 safepoint identities.
    pub fn register_native_f64_debug_polling_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&mut NativeF64ExecutionContext, &[f64]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.host_functions
            .register_native_f64_debug_polling_function(descriptor, callback)
    }

    /// Registers an asynchronous Rust host function that returns a Promise.
    pub fn register_async_host_function<F>(
        &self,
        descriptor: HostFunctionDescriptor,
        callback: F,
    ) -> Result<HostFunctionSlot, HostRegistrationError>
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
            + 'static,
    {
        self.host_functions.register_async(descriptor, callback)
    }

    /// Installs the host-owned executor used by asynchronous Rust exports.
    ///
    /// The executor is shared by all Contexts created from this Runtime.
    pub fn set_async_task_executor(&mut self, executor: Arc<dyn AsyncTaskExecutor>) {
        self.runtime
            .async_tasks
            .borrow_mut()
            .set_executor(Some(executor));
    }

    /// Removes the current host executor; existing tasks retain their executor.
    pub fn clear_async_task_executor(&mut self) {
        self.runtime.async_tasks.borrow_mut().set_executor(None);
    }

    /// Returns the number of unresolved Rust futures owned by this Runtime.
    #[must_use]
    pub fn pending_async_tasks(&self) -> usize {
        self.runtime.async_tasks.borrow().pending_count()
    }

    /// Registers a fixed-signature C-compatible host function.
    ///
    /// The generic callback is retained as the fallback for signature/effect
    /// paths that cannot use the primitive thunk.
    ///
    /// # Safety
    ///
    /// The descriptor and its name pointer must be valid for the duration of
    /// this call. user_data must remain valid until the returned slot is
    /// successfully unregistered. Callback pointers must obey their declared
    /// C-unwind ABI and must not unwind from non-Rust code.
    pub unsafe fn register_c_host_function(
        &self,
        descriptor: &OgmaHostFunctionDescriptor,
    ) -> Result<HostFunctionSlot, HostRegistrationError> {
        // SAFETY: the caller upholds the descriptor pointer and user_data
        // lifetime requirements documented on this method.
        unsafe { self.host_functions.register_c(descriptor) }
    }

    /// Unregisters a host function and invalidates its generation-checked slot.
    pub fn unregister_host_function(
        &self,
        slot: HostFunctionSlot,
    ) -> Result<(), HostRegistrationError> {
        self.host_functions.unregister(slot)?;
        let mut registered = self.registered_export_functions.borrow_mut();
        if let Some(index) = registered.iter().position(|entry| entry.slot == slot) {
            registered.remove(index);
        }
        Ok(())
    }

    /// Creates a persistent JavaScript Function value for a registered host callback.
    ///
    /// The returned value can be passed to JavaScript and invoked through an
    /// ordinary Call expression. It remains rooted until Context::release.
    /// Unregistering the slot invalidates every Function value created from it;
    /// subsequent calls fail closed instead of resolving a recycled slot.
    pub fn create_host_function(
        &mut self,
        slot: HostFunctionSlot,
    ) -> Result<PersistentHandle, ContextError> {
        let token = self
            .host_functions
            .token_for_slot(slot)
            .map_err(ContextError::HostRegistration)?;
        let value = self
            .runtime
            .heap
            .create_host_function(token)
            .map_err(ContextError::Heap)?;
        Ok(PersistentHandle(value))
    }
    /// Executes a function from the loaded, verified module by stable OGMB function ID.
    ///
    /// Obtain the ID from `functions()`; the human-readable source-level name
    /// is not necessarily the executable function identity.
    pub fn execute(
        &mut self,
        entry_function_id: &str,
        arguments: &[Value],
        request: ExecutionRequest,
    ) -> Result<ExecutionReport, ContextError> {
        let options = self.execution_options(&request)?;
        let module = Rc::clone(self.module.as_ref().ok_or(ContextError::ModuleNotLoaded)?);
        let mut host = self.host_functions.clone();
        self.refresh_promise_reaction_capacity(&host);
        let result = module.execute(
            &mut self.runtime.heap,
            entry_function_id,
            arguments,
            &mut host,
            options,
        );
        self.flush_pending_promise_reactions_for(&host)
            .map_err(ContextError::JobQueue)?;
        result.map_err(ContextError::Interpreter)
    }

    /// Creates an owner-thread debugger session for the active verified module.
    ///
    /// Use the returned thread-safe handle from a separate control/transport
    /// thread. This API is available in Debug/Development builds or when the
    /// embedding host explicitly enables the `debugger` feature.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn create_debugger_session(
        &self,
    ) -> Result<(DebuggerSession, DebuggerHandle), ContextError> {
        let module = self.module.as_ref().ok_or(ContextError::ModuleNotLoaded)?;
        module.create_debugger_session().map_err(|error| {
            ContextError::Interpreter(InterpreterError::Debugger(error.to_string()))
        })
    }

    /// Executes the active verified module while servicing a debugger session.
    ///
    /// All VM inspection and mutations remain on this Context's Runtime owner
    /// thread. Debugger commands are applied at interpreter dispatch safepoints.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub fn execute_debugged(
        &mut self,
        entry_function_id: &str,
        arguments: &[Value],
        request: ExecutionRequest,
        debugger: &mut DebuggerSession,
    ) -> Result<ExecutionReport, ContextError> {
        let options = self.execution_options(&request)?;
        let module = Rc::clone(self.module.as_ref().ok_or(ContextError::ModuleNotLoaded)?);
        let mut host = self.host_functions.clone();
        self.refresh_promise_reaction_capacity(&host);
        let result = module.execute_debugged(
            &mut self.runtime.heap,
            entry_function_id,
            arguments,
            &mut host,
            options,
            debugger,
        );
        self.flush_pending_promise_reactions_for(&host)
            .map_err(ContextError::JobQueue)?;
        result.map_err(ContextError::Interpreter)
    }

    /// Executes a function from any retained module by stable module and function IDs.
    ///
    /// This uses the same Runtime heap and host-function registry as the active
    /// module. The module ID is returned by load_module_with_id().
    pub fn execute_in_module(
        &mut self,
        module_id: LoadedModuleId,
        entry_function_id: &str,
        arguments: &[Value],
        request: ExecutionRequest,
    ) -> Result<ExecutionReport, ContextError> {
        let options = self.execution_options(&request)?;
        let module = Rc::clone(&self.loaded_module_entry(module_id)?.executable);
        let mut host = self.host_functions.clone();
        self.refresh_promise_reaction_capacity(&host);
        let result = module.execute(
            &mut self.runtime.heap,
            entry_function_id,
            arguments,
            &mut host,
            options,
        );
        self.flush_pending_promise_reactions_for(&host)
            .map_err(ContextError::JobQueue)?;
        result.map_err(ContextError::Interpreter)
    }

    /// Executes a function by stable OGMB ID and immediately promotes its completion.
    ///
    /// Use the function ID returned by `functions()`, not its source-level name.
    /// This API avoids exposing a transient GC-managed result that could be
    /// collected by the next allocation.
    pub fn execute_persistent(
        &mut self,
        entry_function_id: &str,
        arguments: &[Value],
        request: ExecutionRequest,
    ) -> Result<PersistentExecutionReport, ContextError> {
        let report = self.execute(entry_function_id, arguments, request)?;
        let completion = match report.completion {
            ExecutionCompletion::Return(value) => {
                PersistentCompletion::Return(self.persist(value).map_err(ContextError::Heap)?)
            }
            ExecutionCompletion::Throw(value) => {
                PersistentCompletion::Throw(self.persist(value).map_err(ContextError::Heap)?)
            }
            ExecutionCompletion::Interrupted(reason) => PersistentCompletion::Interrupted(reason),
        };
        Ok(PersistentExecutionReport {
            completion,
            instructions_executed: report.instructions_executed,
            fuel_remaining: report.fuel_remaining,
            max_call_depth_reached: report.max_call_depth_reached,
            max_stack_bytes_reached: report.max_stack_bytes_reached,
            last_location: report.last_location,
        })
    }

    /// Executes a function in a retained module and promotes its completion.
    ///
    /// The returned values remain rooted until Context::release() is called.
    pub fn execute_persistent_in_module(
        &mut self,
        module_id: LoadedModuleId,
        entry_function_id: &str,
        arguments: &[Value],
        request: ExecutionRequest,
    ) -> Result<PersistentExecutionReport, ContextError> {
        let report = self.execute_in_module(module_id, entry_function_id, arguments, request)?;
        let completion = match report.completion {
            ExecutionCompletion::Return(value) => {
                PersistentCompletion::Return(self.persist(value).map_err(ContextError::Heap)?)
            }
            ExecutionCompletion::Throw(value) => {
                PersistentCompletion::Throw(self.persist(value).map_err(ContextError::Heap)?)
            }
            ExecutionCompletion::Interrupted(reason) => PersistentCompletion::Interrupted(reason),
        };
        Ok(PersistentExecutionReport {
            completion,
            instructions_executed: report.instructions_executed,
            fuel_remaining: report.fuel_remaining,
            max_call_depth_reached: report.max_call_depth_reached,
            max_stack_bytes_reached: report.max_stack_bytes_reached,
            last_location: report.last_location,
        })
    }

    /// Loads, links and evaluates a static ESM dependency graph on this Runtime.
    ///
    /// The host resolver exclusively owns module ID and source resolution.
    /// All graph nodes are instantiated before any module body runs, then
    /// named/default import bindings are linked as read-only live aliases.
    /// Cycles are handled by the module evaluation state machine.
    ///
    /// Namespace imports/exports and dynamic import are rejected explicitly;
    /// CommonJS and Node.js package resolution are not part of this contract.
    pub fn evaluate_module_graph<R: ModuleResolver>(
        &mut self,
        entry_module_id: &str,
        resolver: &mut R,
        request: ExecutionRequest,
    ) -> Result<ModuleGraphReport, ModuleGraphError> {
        if entry_module_id.is_empty() || entry_module_id.len() > 4096 {
            return Err(ModuleGraphError::InvalidDescriptor(
                "entry module ID must contain 1..=4096 UTF-8 bytes".to_owned(),
            ));
        }
        let options = self.execution_options(&request)?;

        let reused = self.module_graph.is_some();
        if self.module_graph.is_none() {
            let loaded_module_checkpoint = self.loaded_modules.len();
            let mut temporary_roots = Vec::new();
            let graph_build = (|| -> Result<(), ModuleGraphError> {
                let discovered = discover_module_graph(entry_module_id, resolver)?;
                let packages = discovered.modules;
                let resolved_requests = discovered.resolved_requests;
                let mut module_ids: Vec<_> = packages.keys().cloned().collect();
                module_ids.sort();

                let mut all_artifacts = Vec::new();
                for module_id in &module_ids {
                    let package = packages.get(module_id).expect("module ID from map");
                    all_artifacts.extend(package.artifacts.iter().cloned());
                }
                let executable_id = self.load_module_with_id(all_artifacts)?;
                let executable = Rc::clone(&self.loaded_module_entry(executable_id)?.executable);

                self.runtime
                    .module_graph_roots
                    .try_reserve(module_ids.len())
                    .map_err(|_| ModuleGraphError::Heap(HeapError::AllocationFailed))?;
                temporary_roots
                    .try_reserve_exact(module_ids.len())
                    .map_err(|_| ModuleGraphError::Heap(HeapError::AllocationFailed))?;
                let mut instances = HashMap::<String, ModuleInstance>::new();
                for module_id in &module_ids {
                    let package = packages.get(module_id).expect("module ID from map");
                    let (entry_closure, environment) = executable.instantiate_module_entry(
                        &mut self.runtime.heap,
                        &package.descriptor.entry_function,
                    )?;
                    let root = self
                        .runtime
                        .heap
                        .retain_host_value(entry_closure)
                        .map_err(ModuleGraphError::Heap)?;
                    temporary_roots.push(root);
                    instances.insert(
                        module_id.clone(),
                        ModuleInstance {
                            descriptor: package.descriptor.clone(),
                            dependencies: resolved_module_dependencies(
                                module_id,
                                &package.descriptor,
                                &resolved_requests,
                            ),
                            environment,
                            entry_closure: root,
                            state: ModuleEvaluationState::Linked,
                            failure_module_id: None,
                        },
                    );
                }

                // Link the entire graph only after every module environment exists.
                for module_id in &module_ids {
                    let package = packages.get(module_id).expect("module ID from map");
                    let importer = instances.get(module_id).expect("instantiated module");
                    for import in &package.descriptor.imports {
                        match import.kind {
                            ModuleImportKind::SideEffect => continue,
                            ModuleImportKind::Namespace => {
                                return Err(ModuleGraphError::UnsupportedNamespace {
                                    module_id: module_id.clone(),
                                });
                            }
                            ModuleImportKind::Default | ModuleImportKind::Named => {}
                        }
                        let local_binding = import.local_binding.as_deref().ok_or_else(|| {
                            ModuleGraphError::InvalidDescriptor(format!(
                                "module {module_id:?} import {:?} has no local binding identity",
                                import.specifier
                            ))
                        })?;
                        let imported_name = import.imported_name.as_deref().ok_or_else(|| {
                            ModuleGraphError::InvalidDescriptor(format!(
                                "module {module_id:?} import {:?} has no imported name",
                                import.specifier
                            ))
                        })?;
                        let dependency_id = resolved_requests
                            .get(&(module_id.clone(), import.specifier.clone()))
                            .ok_or_else(|| {
                                ModuleGraphError::InvalidDescriptor(format!(
                                    "module {module_id:?} import {:?} was not resolved",
                                    import.specifier
                                ))
                            })?;
                        let mut visited = std::collections::HashSet::new();
                        let target = resolve_module_export(
                            dependency_id,
                            imported_name,
                            &packages,
                            &resolved_requests,
                            &mut visited,
                        )?
                        .ok_or_else(|| {
                            ModuleGraphError::MissingExport {
                                module_id: dependency_id.clone(),
                                export_name: imported_name.to_owned(),
                            }
                        })?;
                        let exporter = instances
                            .get(&target.0)
                            .expect("export source instantiated");
                        executable.link_import_binding(
                            &mut self.runtime.heap,
                            ModuleBindingLink {
                                importer_environment_id: &importer.descriptor.environment,
                                importer_binding_id: local_binding,
                                importer_environment: importer.environment,
                                exporter_environment_id: &exporter.descriptor.environment,
                                exporter_binding_id: &target.1,
                                exporter_environment: exporter.environment,
                            },
                        )?;
                    }
                }

                self.runtime
                    .module_graph_roots
                    .extend(temporary_roots.iter().copied());
                self.module_graph = Some(ModuleGraphRuntime {
                    executable_id,
                    modules: instances,
                    resolved_requests,
                });
                Ok(())
            })();
            if let Err(error) = graph_build {
                for root in temporary_roots {
                    let _ = self.runtime.heap.release_host_handle(root);
                }
                while self.loaded_modules.len() > loaded_module_checkpoint {
                    let removed = self.loaded_modules.pop().expect("length checked above");
                    self.host_functions
                        .unregister_module_owner(&removed.executable);
                }
                self.module = self
                    .loaded_modules
                    .last()
                    .map(|entry| Rc::clone(&entry.executable));
                return Err(error);
            }
        }

        let executable_id = self
            .module_graph
            .as_ref()
            .expect("graph initialized above")
            .executable_id;
        if !self
            .module_graph
            .as_ref()
            .expect("graph initialized above")
            .modules
            .contains_key(entry_module_id)
        {
            return Err(ModuleGraphError::GraphAlreadyInstantiated);
        }
        let executable = Rc::clone(&self.loaded_module_entry(executable_id)?.executable);
        let mut host = self.host_functions.clone();
        self.refresh_promise_reaction_capacity(&host);
        let mut evaluations = Vec::new();
        let evaluation = {
            let graph = self.module_graph.as_mut().expect("graph initialized above");
            evaluate_module_recursive(
                &executable,
                &mut self.runtime.heap,
                &mut host,
                graph,
                entry_module_id,
                &options,
                &mut evaluations,
            )
        };
        self.flush_pending_promise_reactions_for(&host)?;
        let failure = evaluation?;

        let graph = self.module_graph.as_ref().expect("graph initialized above");
        let mut modules_instantiated: Vec<_> = graph.modules.keys().cloned().collect();
        modules_instantiated.sort();
        Ok(ModuleGraphReport {
            entry_module_id: entry_module_id.to_owned(),
            executable_id,
            modules_instantiated,
            evaluations,
            reused_module_cache: reused,
            failure,
        })
    }

    /// Reads a linked module export and promotes the value to a persistent host root.
    ///
    /// Named re-exports and star exports are resolved through the cached module
    /// graph. Namespace exports are rejected until a namespace exotic object
    /// implementation exists.
    pub fn read_module_export(
        &mut self,
        module_id: &str,
        export_name: &str,
    ) -> Result<PersistentHandle, ModuleGraphError> {
        let graph = self
            .module_graph
            .as_ref()
            .ok_or(ModuleGraphError::GraphAlreadyInstantiated)?;
        let mut visited = std::collections::HashSet::new();
        let (owner_id, binding_id) = resolve_graph_export(
            module_id,
            export_name,
            &graph.modules,
            &graph.resolved_requests,
            &mut visited,
        )?
        .ok_or_else(|| ModuleGraphError::MissingExport {
            module_id: module_id.to_owned(),
            export_name: export_name.to_owned(),
        })?;
        let instance = graph
            .modules
            .get(&owner_id)
            .expect("resolved module exists");
        let executable = Rc::clone(&self.loaded_module_entry(graph.executable_id)?.executable);
        let value = executable.read_module_binding(
            &self.runtime.heap,
            &instance.descriptor.environment,
            &binding_id,
            instance.environment,
        )?;
        self.persist(value).map_err(ModuleGraphError::Heap)
    }

    /// Reads a module-local binding by its stable compiler binding ID.
    ///
    /// This is intended for embedders and integration tests that inspect
    /// imported bindings directly; ordinary applications should use exports.
    pub fn read_module_binding(
        &mut self,
        module_id: &str,
        binding_id: &str,
    ) -> Result<PersistentHandle, ModuleGraphError> {
        let graph = self
            .module_graph
            .as_ref()
            .ok_or(ModuleGraphError::GraphAlreadyInstantiated)?;
        let instance = graph.modules.get(module_id).ok_or_else(|| {
            ModuleGraphError::InvalidDescriptor(format!(
                "unknown instantiated module {module_id:?}"
            ))
        })?;
        let executable = Rc::clone(&self.loaded_module_entry(graph.executable_id)?.executable);
        let value = executable.read_module_binding(
            &self.runtime.heap,
            &instance.descriptor.environment,
            binding_id,
            instance.environment,
        )?;
        self.persist(value).map_err(ModuleGraphError::Heap)
    }

    /// Allocates an ECMAScript string from UTF-8 host text.
    pub fn create_string(&mut self, text: &str) -> Result<Value, HeapError> {
        self.runtime.heap.allocate_string(text)
    }

    /// Allocates a plain ECMAScript object in this Runtime.
    pub fn create_object(&mut self) -> Result<Value, HeapError> {
        self.runtime.heap.allocate_object()
    }

    /// Returns this Runtime's persistent globalThis object.
    pub fn global_this(&self) -> Result<Value, HeapError> {
        self.runtime
            .heap
            .resolve_host_handle(self.runtime.global_this)
    }

    /// Defines an own enumerable, writable and configurable data property.
    ///
    /// The object and value are transient managed values. Root them with
    /// persist() when they must survive another allocation or collection.
    pub fn define_own_data_property(
        &mut self,
        object: Value,
        name: &str,
        value: Value,
    ) -> Result<(), HeapError> {
        let key = self.runtime.heap.intern_property_key(name)?;
        if self.runtime.heap.define_own_property(
            object,
            key,
            PropertyDescriptor::data(value, true, true, true),
        )? {
            Ok(())
        } else {
            Err(HeapError::ReadOnlyProperty)
        }
    }

    /// Performs ordinary property assignment with the supplied object as receiver.
    ///
    /// Unlike define_own_data_property, this preserves existing non-configurable
    /// property attributes and updates a writable data property as JavaScript
    /// assignment does (for example, replacing an ordinary function's prototype).
    pub fn set_property(
        &mut self,
        object: Value,
        name: &str,
        value: Value,
    ) -> Result<(), HeapError> {
        let key = self.runtime.heap.intern_property_key(name)?;
        self.runtime.heap.set_property_or_throw(object, key, value)
    }

    /// Reads an own or inherited data property by static name.
    pub fn get_property(&mut self, object: Value, name: &str) -> Result<Value, HeapError> {
        let key = self.runtime.heap.intern_property_key(name)?;
        self.runtime.heap.get_property(object, key)
    }

    /// Reads a String as UTF-16 code units without losing unpaired surrogates.
    pub fn read_string_utf16(&self, value: Value) -> Result<Vec<u16>, HeapError> {
        self.runtime.heap.string_utf16(value).map(ToOwned::to_owned)
    }

    /// Promotes a value to an opaque, generation-checked persistent host root.
    pub fn persist(&mut self, value: Value) -> Result<PersistentHandle, HeapError> {
        self.runtime
            .heap
            .retain_host_value(value)
            .map(PersistentHandle)
    }

    /// Promotes an ordinary JavaScript object to an opaque persistent handle.
    ///
    /// The handle is Runtime- and thread-affine, survives tracing GC, and must
    /// be released explicitly. It does not expose the object's heap address or layout.
    pub fn persist_object(&mut self, value: Value) -> Result<PersistentObjectHandle, HeapError> {
        if value.value_type() != ValueType::Object {
            return Err(HeapError::InvalidObjectKind);
        }
        self.persist(value).map(PersistentObjectHandle)
    }

    /// Resolves a persistent object handle to a transient Runtime Value.
    pub fn resolve_object(&self, handle: PersistentObjectHandle) -> Result<Value, HeapError> {
        let value = self.resolve(handle.0)?;
        if value.value_type() != ValueType::Object {
            return Err(HeapError::InvalidObjectKind);
        }
        Ok(value)
    }

    /// Releases a persistent object handle and invalidates its generation.
    pub fn release_object(&mut self, handle: PersistentObjectHandle) -> Result<(), HeapError> {
        self.release(handle.0)
    }

    /// Promotes a JavaScript Function to an opaque persistent handle.
    pub fn persist_function(
        &mut self,
        value: Value,
    ) -> Result<PersistentFunctionHandle, HeapError> {
        if value.value_type() != ValueType::Function {
            return Err(HeapError::NotCallable);
        }
        self.persist(value).map(PersistentFunctionHandle)
    }

    /// Resolves a persistent Function handle to a transient Runtime Value.
    pub fn resolve_function(&self, handle: PersistentFunctionHandle) -> Result<Value, HeapError> {
        let value = self.resolve(handle.0)?;
        if value.value_type() != ValueType::Function {
            return Err(HeapError::NotCallable);
        }
        Ok(value)
    }

    /// Releases a persistent Function handle and invalidates its generation.
    pub fn release_function(&mut self, handle: PersistentFunctionHandle) -> Result<(), HeapError> {
        self.release(handle.0)
    }

    /// Resolves a persistent handle to a transient Runtime value.
    pub fn resolve(&self, handle: PersistentHandle) -> Result<Value, HeapError> {
        self.runtime.heap.resolve_host_handle(handle.0)
    }

    /// Releases a persistent root and invalidates its handle.
    pub fn release(&mut self, handle: PersistentHandle) -> Result<(), HeapError> {
        self.runtime.heap.release_host_handle(handle.0)
    }

    /// Opens a strict-LIFO temporary root scope.
    pub fn open_root_scope(&mut self) -> Result<RootScope<'_>, HeapError> {
        let token = self.runtime.heap.open_scope()?;
        Ok(RootScope {
            heap: &mut self.runtime.heap,
            token: Some(token),
        })
    }

    /// Performs a full tracing collection and returns its accounting report.
    pub fn collect(&mut self) -> Result<CollectionReport, HeapError> {
        self.runtime.heap.collect()
    }

    /// Returns heap and root statistics for this Context's Runtime.
    #[must_use]
    pub fn heap_stats(&self) -> HeapStats {
        self.runtime.heap.stats()
    }

    /// Returns the active root-provider inventory for inspection and diagnostics.
    #[must_use]
    pub fn root_snapshot(&self) -> RootSnapshot {
        self.runtime.heap.root_snapshot()
    }

    /// Returns metadata for active native frames at their published safepoints.
    #[must_use]
    pub fn native_frame_snapshots(&self) -> Vec<NativeFrameSnapshot> {
        self.runtime.heap.native_frame_snapshots()
    }

    /// Returns the configured capacity for the Runtime-owned PromiseJobs queue.
    #[must_use]
    pub const fn pending_job_limit(&self) -> usize {
        self.runtime.config.max_pending_jobs
    }
}

/// Typed persistent handle for an ordinary JavaScript object.
///
/// This token is opaque, generation checked, Runtime/thread affine and !Send/!Sync.
/// Its GC root remains active until Context::release_object is called.
///
/// ```compile_fail
/// use ogma_embedding::PersistentObjectHandle;
/// fn require_send<T: Send>(_: T) {}
/// fn cannot_transfer(handle: PersistentObjectHandle) {
///     require_send(handle);
/// }
/// ```
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PersistentObjectHandle(PersistentHandle);

impl std::fmt::Debug for PersistentObjectHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PersistentObjectHandle(<opaque>)")
    }
}

/// Typed persistent handle for a JavaScript Function.
///
/// This token is opaque, generation checked, Runtime/thread affine and !Send/!Sync.
/// Its GC root remains active until Context::release_function is called.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PersistentFunctionHandle(PersistentHandle);

impl std::fmt::Debug for PersistentFunctionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PersistentFunctionHandle(<opaque>)")
    }
}

/// Opaque persistent host root. It contains no Value bits or heap pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PersistentHandle(HostHandle);

impl std::fmt::Debug for PersistentHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PersistentHandle(<opaque>)")
    }
}

/// RAII temporary root scope. It closes on Drop and cannot outlive its Runtime.
pub struct RootScope<'context> {
    heap: &'context mut Heap,
    token: Option<ScopeToken>,
}

impl RootScope<'_> {
    /// Adds a transient value to the active scope's precise root set.
    pub fn root(&mut self, value: Value) -> Result<(), HeapError> {
        let token = self.token.ok_or(HeapError::InvalidScope)?;
        self.heap.scope_root(token, value)
    }

    /// Runs a full tracing collection while this root scope remains active.
    pub fn collect(&mut self) -> Result<CollectionReport, HeapError> {
        self.heap.collect()
    }

    /// Closes the scope explicitly. Drop closes it if this method is not called.
    pub fn close(mut self) -> Result<(), HeapError> {
        let token = self.token.take().ok_or(HeapError::InvalidScope)?;
        self.heap.close_scope(token)
    }
}

impl Drop for RootScope<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.heap.close_scope(token);
        }
    }
}

/// Persistent completion returned by Context execution with root promotion.
#[derive(Clone, Copy, Debug)]
pub enum PersistentCompletion {
    /// The function returned a value retained by the Runtime.
    Return(PersistentHandle),
    /// The function threw a value retained by the Runtime.
    Throw(PersistentHandle),
    /// The execution was cooperatively interrupted.
    Interrupted(ExecutionInterruption),
}

/// Execution accounting with managed Return/Throw values.
#[derive(Clone, Debug)]
pub struct PersistentExecutionReport {
    /// Managed completion with explicitly persistent values.
    pub completion: PersistentCompletion,
    /// Number of dispatched instructions, including nested host executions.
    pub instructions_executed: u64,
    /// Remaining shared instruction fuel.
    pub fuel_remaining: u64,
    /// Maximum nested activation depth reached.
    pub max_call_depth_reached: u32,
    /// Peak estimated active VM frame/register-stack bytes.
    pub max_stack_bytes_reached: usize,
    /// Source location of the last dispatched instruction.
    pub last_location: Option<InstructionLocation>,
}

/// Failure while executing a Context.
#[derive(Debug)]
pub enum ContextError {
    /// No verified module has been loaded.
    ModuleNotLoaded,
    /// The requested module ID is not retained by this Context.
    LoadedModuleNotFound(LoadedModuleId),
    /// Per-execution configuration is invalid.
    Configuration(ConfigurationError),
    /// Interpreter rejected loading or execution.
    Interpreter(InterpreterError),
    /// Heap operation failed while promoting a completion.
    Heap(HeapError),
    /// A PromiseJob reaction could not be transferred to the Runtime queue.
    JobQueue(JobQueueError),
    /// A registered host function slot was invalid while creating a JS function value.
    HostRegistration(HostRegistrationError),
}

/// Rust host-function descriptor. IDs are stable within ABI major 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFunctionDescriptor {
    /// Non-zero stable ID chosen by the embedding application.
    pub function_id: u64,
    /// UTF-8 capability/export name used by verified bytecode.
    pub name: String,
    /// Capability bits required at each invocation.
    pub required_capabilities: u64,
    /// Declared host-function effects.
    pub effects: u32,
}

impl HostFunctionDescriptor {
    /// Creates a generic host-function descriptor with no required capabilities.
    #[must_use]
    pub fn new(function_id: u64, name: impl Into<String>) -> Self {
        Self {
            function_id,
            name: name.into(),
            required_capabilities: 0,
            effects: 0,
        }
    }

    /// Sets the capability mask checked on every invocation.
    #[must_use]
    pub const fn requiring_capabilities(mut self, capabilities: u64) -> Self {
        self.required_capabilities = capabilities;
        self
    }

    /// Sets the declared callback effects.
    #[must_use]
    pub const fn with_effects(mut self, effects: u32) -> Self {
        self.effects = effects;
        self
    }
}

/// Opaque generation-checked host-function table slot.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostFunctionSlot {
    /// Identity of the owning host registry.
    pub registry_id: u64,
    /// Zero-based index in the registry slot table.
    pub slot_index: u32,
    /// Generation used to reject stale registrations.
    pub slot_generation: u32,
    /// ABI major version of the registration token.
    pub abi_major: u16,
    /// Minimum ABI minor version of the registration token.
    pub abi_minor: u16,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl std::fmt::Debug for HostFunctionSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HostFunctionSlot(<opaque>)")
    }
}

/// Registration or lifecycle failure for a host function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRegistrationError {
    /// The call originated from a non-owner thread.
    WrongThread,
    /// Descriptor fields, effects, signature or name are invalid.
    InvalidDescriptor,
    /// Function ID is already registered in this table.
    DuplicateFunctionId,
    /// Function name is already registered in this table.
    DuplicateName,
    /// A different capability has the same stable native-call identity.
    DuplicateCapabilityIdentity,
    /// Slot is stale or belongs to another registry.
    StaleSlot,
    /// A callback is active; unregister may be retried after it returns.
    Busy,
    /// A slot generation cannot be advanced safely.
    GenerationExhausted,
    /// Registry identity space was exhausted.
    RegistryIdentityExhausted,
}

/// Opaque owner-thread Runtime pointer supplied to C host callbacks.
pub struct OgmaRuntime {
    runtime_id: u64,
    owner_thread: ThreadId,
    active_context_ptr: Cell<*mut c_void>,
    active_context: Cell<OgmaContextHandle>,
    next_handle_id: Cell<u64>,
    active_handles: RefCell<HashMap<OgmaHandle, HostCallRoot>>,
    handle_frames: RefCell<Vec<Vec<OgmaHandle>>>,
    next_native_frame_id: Cell<u64>,
    active_native_frames: RefCell<HashMap<OgmaNativeFrameHandle, ActiveNativeFrame>>,
    native_frame_stacks: RefCell<Vec<Vec<OgmaNativeFrameHandle>>>,
}

// SAFETY: OgmaRuntime is intentionally owner-thread-affine. All methods that
// touch Cell/RefCell state and all exported callback helpers validate the
// immutable owner_thread field before accessing that state. Non-owner callers
// return WrongThread without touching the interior-mutability fields. The
// unsafe C API requires the runtime pointer to remain alive during each call.
unsafe impl Sync for OgmaRuntime {}

/// Fixed-size opaque handle for one Context in a Runtime.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaContextHandle {
    opaque: [u64; 5],
}

/// Fixed-size opaque transient value handle.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaHandle {
    opaque: [u64; 5],
}

/// Fixed-size opaque temporary root-scope handle.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaRootScopeHandle {
    opaque: [u64; 5],
}

/// Fixed-size opaque persistent value handle.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaPersistentHandle {
    opaque: [u64; 5],
}

/// Fixed-size opaque host callback registration handle.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaCallbackHandle {
    opaque: [u64; 5],
}

/// Opaque handle for one active native shadow-root frame.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OgmaNativeFrameHandle {
    opaque: [u64; 5],
}

/// Versioned descriptor for one native function's precise shadow-root maps.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OgmaNativeFrameDescriptorV1 {
    /// Must equal `size_of::<OgmaNativeFrameDescriptorV1>()`.
    pub struct_size: u32,
    /// Native root protocol version.
    pub protocol_version: u32,
    /// Stable non-zero native function identity.
    pub function_id: u64,
    /// Number of shadow-root slots allocated by the native frame.
    pub root_slot_count: u32,
    /// Number of entries in `safepoints`.
    pub safepoint_count: u32,
    /// Read-only array of precise safepoint maps.
    pub safepoints: *const OgmaNativeSafepointMapV1,
}

/// One native safepoint's exact sorted set of live shadow-root slots.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OgmaNativeSafepointMapV1 {
    /// Must equal `size_of::<OgmaNativeSafepointMapV1>()`.
    pub struct_size: u32,
    /// Stable function-local safepoint identity.
    pub safepoint_id: u32,
    /// Number of entries in `live_slots`.
    pub live_slot_count: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// Sorted unique root slot indices live at this safepoint.
    pub live_slots: *const u32,
}

/// One boxed live JavaScript value published into a native shadow-root slot.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OgmaNativeRootSlotV1 {
    /// Zero-based slot index from the frame descriptor.
    pub slot: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// Opaque callback-scoped JavaScript value handle; only managed references are traced by the Heap.
    pub value: OgmaHandle,
}

#[derive(Clone, Copy)]
struct ActiveNativeFrame {
    token: NativeFrameToken,
    execution_frame: ExecutionFrameToken,
    #[cfg(any(debug_assertions, feature = "debugger"))]
    function_id: u64,
}

/// Distinguish an invalid frame handle from a valid outer frame blocked by LIFO order.
fn require_top_native_frame(
    runtime: &OgmaRuntime,
    frame: OgmaNativeFrameHandle,
) -> Result<(), OgmaStatus> {
    let stacks = runtime.native_frame_stacks.borrow();
    let stack = stacks.last().ok_or(OgmaStatus::BUSY)?;
    if stack.last() == Some(&frame) {
        return Ok(());
    }
    if stacks.iter().any(|active| active.contains(&frame)) {
        Err(OgmaStatus::BUSY)
    } else {
        Err(OgmaStatus::STALE_HANDLE)
    }
}

const MAX_NATIVE_FRAME_MAP_ENTRIES: usize = MAX_NATIVE_SAFEPOINTS;
/// Native safepoint flag requesting an immediate full Runtime collection.
pub const NATIVE_SAFEPOINT_COLLECT: u32 = 1 << 0;

/// Completion kind for a normal JavaScript return.
pub const COMPLETION_NORMAL: u32 = 0;
/// Completion kind for a JavaScript throw.
pub const COMPLETION_THROW: u32 = 1;
/// Completion kind for a JavaScript return completion.
pub const COMPLETION_RETURN: u32 = 2;
/// Completion kind for a JavaScript break completion.
pub const COMPLETION_BREAK: u32 = 3;
/// Completion kind for a JavaScript continue completion.
pub const COMPLETION_CONTINUE: u32 = 4;
/// Completion kind for an interrupted synchronous host callback (ABI 1.8+).
/// The reserved field carries one EXECUTION_INTERRUPTION_* reason and value must be zero.
pub const COMPLETION_INTERRUPTED: u32 = 5;

/// C-compatible completion carrying an opaque Runtime value.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OgmaCompletion {
    /// One of the COMPLETION_* tags. COMPLETION_INTERRUPTED requires ABI 1.8+.
    pub kind: u32,
    /// Zero except for ABI 1.8+ COMPLETION_INTERRUPTED, where it carries the
    /// EXECUTION_INTERRUPTION_* reason.
    pub reserved: u32,
    /// Opaque completion value; must be zero for COMPLETION_INTERRUPTED.
    pub value: OgmaHandle,
}

/// Result of a reentrant native-to-interpreter call (ABI 1.2).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OgmaExecutionCompletionV1 {
    /// Must equal the exact fixed size of this record.
    pub struct_size: u32,
    /// Return, Throw or Interrupted completion kind.
    pub kind: u32,
    /// Interruption reason; zero for Return and Throw.
    pub interruption: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// Callback-scoped completion value; undefined for Interrupted.
    pub value: OgmaHandle,
}

/// Native execution call returned a normal JavaScript value.
pub const EXECUTION_COMPLETION_RETURN: u32 = 0;
/// Native execution call returned a JavaScript Throw completion.
pub const EXECUTION_COMPLETION_THROW: u32 = 1;
/// Native execution call was interrupted by the shared budget or cancellation.
pub const EXECUTION_COMPLETION_INTERRUPTED: u32 = 2;

/// A native poll did not observe an interruption.
pub const EXECUTION_INTERRUPTION_NONE: u32 = 0;
/// Shared instruction fuel was exhausted.
pub const EXECUTION_INTERRUPTION_FUEL_EXHAUSTED: u32 = 1;
/// The shared cancellation token was cancelled.
pub const EXECUTION_INTERRUPTION_CANCELLED: u32 = 2;
/// The shared execution deadline expired.
pub const EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED: u32 = 3;

/// Generic host callback from the canonical ABI-v1 host-call contract.
pub type OgmaHostCallback = unsafe extern "C-unwind" fn(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus;

/// Typed primitive (f64, f64) -> f64 callback.
pub type OgmaPrimitiveF64Thunk = unsafe extern "C-unwind" fn(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    left: f64,
    right: f64,
    out_result: *mut f64,
    user_data: *mut c_void,
) -> OgmaStatus;

/// Typed (OgmaHandle, OgmaHandle) -> f64 callback.
pub type OgmaNumberHandleF64Thunk = unsafe extern "C-unwind" fn(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    left: OgmaHandle,
    right: OgmaHandle,
    out_result: *mut f64,
    user_data: *mut c_void,
) -> OgmaStatus;

/// Generic host signature tag from the canonical ABI-v1 descriptor.
pub const SIGNATURE_GENERIC: u32 = 0;
/// Primitive f64 binary signature tag.
pub const SIGNATURE_F64_BINARY: u32 = 1;
/// Opaque number-handle binary signature tag.
pub const SIGNATURE_NUMBER_HANDLE_BINARY: u32 = 2;
/// Stable signature identity for generic host functions.
pub const SIGNATURE_ID_GENERIC: u64 = 0;
/// Stable signature identity for (f64, f64) -> f64.
pub const SIGNATURE_ID_F64_BINARY: u64 = 0x1001;
/// Stable signature identity for (OgmaHandle, OgmaHandle) -> f64.
pub const SIGNATURE_ID_NUMBER_HANDLE_BINARY: u64 = 0x1002;

/// Host-function descriptor with the exact canonical ABI-v1 field layout.
///
/// The inline name buffer and reserved fields intentionally match the M0
/// ogma_host_dispatch.h contract; do not reorder or append fields.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OgmaHostFunctionDescriptor {
    /// Must equal size_of::<OgmaHostFunctionDescriptor>().
    pub struct_size: u32,
    /// Descriptor schema version; currently 1.
    pub descriptor_version: u16,
    /// Required ABI major.
    pub abi_major: u16,
    /// Minimum ABI minor.
    pub abi_minor: u16,
    /// Reserved; must be zero.
    pub reserved: u16,
    /// Stable non-zero host function identity.
    pub function_id: u64,
    /// Inline UTF-8 function name.
    pub name: [u8; 128],
    /// Number of valid bytes in name.
    pub name_len: u16,
    /// Reserved; must be zero.
    pub reserved_name: u16,
    /// One of the SIGNATURE_* tags.
    pub signature: u32,
    /// Stable signature ID matching the signature tag.
    pub signature_id: u64,
    /// Declared host effect bitset.
    pub effects: u32,
    /// Reserved; must be zero.
    pub reserved_effects: u32,
    /// Capabilities required for every invocation.
    pub required_capabilities: u64,
    /// Optional primitive f64 thunk.
    pub primitive_f64_thunk: Option<OgmaPrimitiveF64Thunk>,
    /// Optional opaque number-handle thunk.
    pub number_handle_f64_thunk: Option<OgmaNumberHandleF64Thunk>,
    /// Required generic callback fallback.
    pub generic_callback: Option<OgmaHostCallback>,
    /// Host-owned callback data, valid until unregistration succeeds.
    pub user_data: *mut c_void,
}

impl OgmaRuntime {
    fn new(runtime_id: u64) -> Self {
        Self {
            runtime_id,
            owner_thread: thread::current().id(),
            active_context_ptr: Cell::new(std::ptr::null_mut()),
            active_context: Cell::new(OgmaContextHandle::default()),
            next_handle_id: Cell::new(1),
            active_handles: RefCell::new(HashMap::new()),
            handle_frames: RefCell::new(Vec::new()),
            next_native_frame_id: Cell::new(1),
            active_native_frames: RefCell::new(HashMap::new()),
            native_frame_stacks: RefCell::new(Vec::new()),
        }
    }

    fn context_handle(&self, context_id: u64) -> OgmaContextHandle {
        OgmaContextHandle {
            opaque: [
                self.runtime_id,
                context_id,
                ABI_VERSION as u64,
                ABI_MINOR as u64,
                0,
            ],
        }
    }

    fn enter_call(
        self: &Rc<Self>,
        host_context: *mut c_void,
        context: OgmaContextHandle,
    ) -> Result<ActiveCContextGuard, HostError> {
        if thread::current().id() != self.owner_thread || host_context.is_null() {
            return Err(HostError::Denied);
        }
        {
            let mut frames = self.handle_frames.borrow_mut();
            frames.try_reserve(1).map_err(|_| HostError::Denied)?;
        }
        {
            let mut frames = self.native_frame_stacks.borrow_mut();
            frames.try_reserve(1).map_err(|_| HostError::Denied)?;
        }
        self.handle_frames.borrow_mut().push(Vec::new());
        self.native_frame_stacks.borrow_mut().push(Vec::new());
        let previous_context_ptr = self.active_context_ptr.replace(host_context);
        let previous_context = self.active_context.replace(context);
        Ok(ActiveCContextGuard {
            runtime: Rc::clone(self),
            host_context,
            previous_context_ptr,
            previous_context,
        })
    }

    fn create_temp_handle(
        &self,
        host_context: &mut HostCallContext<'_>,
        context: OgmaContextHandle,
        value: Value,
    ) -> Result<OgmaHandle, HostError> {
        if self.active_context.get() != context {
            return Err(HostError::Denied);
        }
        let id = self.next_handle_id.get();
        let next_id = id.checked_add(1).ok_or(HostError::Denied)?;
        {
            let mut frames = self.handle_frames.borrow_mut();
            let Some(frame) = frames.last_mut() else {
                return Err(HostError::Denied);
            };
            if frame.len() >= MAX_C_CALLBACK_HANDLES {
                return Err(HostError::Denied);
            }
            frame.try_reserve(1).map_err(|_| HostError::Denied)?;
        }
        self.active_handles
            .borrow_mut()
            .try_reserve(1)
            .map_err(|_| HostError::Denied)?;
        let root = host_context
            .retain_value(value)
            .map_err(HostError::Runtime)?;
        let handle = OgmaHandle {
            opaque: [self.runtime_id, context.opaque[1], id, 1, 0],
        };
        self.active_handles.borrow_mut().insert(handle, root);
        self.handle_frames
            .borrow_mut()
            .last_mut()
            .ok_or(HostError::Denied)?
            .push(handle);
        self.next_handle_id.set(next_id);
        Ok(handle)
    }

    fn resolve_temp_handle(
        &self,
        host_context: &HostCallContext<'_>,
        context: OgmaContextHandle,
        handle: OgmaHandle,
    ) -> Result<Value, HostError> {
        if handle == OgmaHandle::default() {
            return Ok(Value::undefined());
        }
        if self.active_context.get() != context {
            return Err(HostError::Denied);
        }
        let root = self
            .active_handles
            .borrow()
            .get(&handle)
            .copied()
            .ok_or(HostError::Denied)?;
        host_context.resolve_root(root).map_err(HostError::Runtime)
    }
}

struct ActiveCContextGuard {
    runtime: Rc<OgmaRuntime>,
    host_context: *mut c_void,
    previous_context_ptr: *mut c_void,
    previous_context: OgmaContextHandle,
}

impl Drop for ActiveCContextGuard {
    fn drop(&mut self) {
        let native_frames = self
            .runtime
            .native_frame_stacks
            .borrow_mut()
            .pop()
            .unwrap_or_default();
        let handles = self
            .runtime
            .handle_frames
            .borrow_mut()
            .pop()
            .unwrap_or_default();
        if !self.host_context.is_null() {
            // SAFETY: enter_call stores a pointer derived from the active
            // HostCallContext mutable borrow. This guard is dropped before
            // that callback invocation returns and before the borrow is used
            // again. The pointer is never retained beyond this scope.
            let host_context = unsafe { &mut *self.host_context.cast::<HostCallContext<'_>>() };
            for frame_handle in native_frames.into_iter().rev() {
                let frame = self
                    .runtime
                    .active_native_frames
                    .borrow_mut()
                    .remove(&frame_handle);
                if let Some(frame) = frame {
                    let execution_top = host_context
                        .validate_native_execution_frame(frame.execution_frame)
                        .is_ok();
                    let _ = host_context.leave_native_frame(frame.token);
                    if execution_top {
                        let _ = host_context.pop_native_execution_frame(frame.execution_frame);
                    }
                }
            }
            let mut roots = self.runtime.active_handles.borrow_mut();
            for handle in handles {
                if let Some(root) = roots.remove(&handle) {
                    let _ = host_context.release_root(root);
                }
            }
        }
        self.runtime
            .active_context_ptr
            .set(self.previous_context_ptr);
        self.runtime.active_context.set(self.previous_context);
    }
}

unsafe fn active_c_host_context<'runtime, 'context>(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
) -> Result<
    (
        &'runtime OgmaRuntime,
        &'context mut HostCallContext<'context>,
    ),
    OgmaStatus,
> {
    if runtime.is_null() {
        return Err(OgmaStatus::INVALID_ARGUMENT);
    }
    // SAFETY: the caller supplies the Runtime pointer received in its callback.
    let runtime = unsafe { &*runtime };
    if thread::current().id() != runtime.owner_thread {
        return Err(OgmaStatus::WRONG_THREAD);
    }
    if runtime.active_context.get() != context {
        return Err(OgmaStatus::STALE_HANDLE);
    }
    let host_context = runtime.active_context_ptr.get();
    if host_context.is_null() {
        return Err(OgmaStatus::BUSY);
    }
    // SAFETY: ActiveCContextGuard installs this pointer from the current
    // mutable HostCallContext borrow and resets it before callback dispatch
    // returns. The pointer never escapes the active callback helpers.
    Ok((runtime, unsafe {
        &mut *host_context.cast::<HostCallContext<'context>>()
    }))
}

unsafe fn copy_native_frame_descriptor(
    descriptor: *const OgmaNativeFrameDescriptorV1,
) -> Result<NativeFrameDescriptor, OgmaStatus> {
    if descriptor.is_null() {
        return Err(OgmaStatus::INVALID_ARGUMENT);
    }
    // SAFETY: caller guarantees descriptor storage is readable for this call.
    let descriptor = unsafe { *descriptor };
    if descriptor.struct_size as usize != std::mem::size_of::<OgmaNativeFrameDescriptorV1>()
        || descriptor.protocol_version != NATIVE_ROOT_PROTOCOL_VERSION
        || descriptor.function_id == 0
        || descriptor.root_slot_count as usize > MAX_NATIVE_ROOT_SLOTS
        || descriptor.safepoint_count == 0
        || descriptor.safepoint_count as usize > MAX_NATIVE_FRAME_MAP_ENTRIES
        || descriptor.safepoints.is_null()
    {
        return Err(OgmaStatus::INVALID_ARGUMENT);
    }
    // SAFETY: caller supplies a readable array of the declared length.
    let source_maps = unsafe {
        std::slice::from_raw_parts(descriptor.safepoints, descriptor.safepoint_count as usize)
    };
    let mut safepoints = Vec::new();
    safepoints
        .try_reserve_exact(source_maps.len())
        .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
    let mut total_live_slots = 0_usize;
    for source in source_maps {
        total_live_slots = total_live_slots
            .checked_add(source.live_slot_count as usize)
            .ok_or(OgmaStatus::INVALID_ARGUMENT)?;
        if total_live_slots > MAX_NATIVE_ROOT_MAP_ENTRIES
            || source.struct_size as usize != std::mem::size_of::<OgmaNativeSafepointMapV1>()
            || source.reserved != 0
            || source.live_slot_count as usize > descriptor.root_slot_count as usize
            || (source.live_slot_count != 0 && source.live_slots.is_null())
        {
            return Err(OgmaStatus::INVALID_ARGUMENT);
        }
        let live_slots = if source.live_slot_count == 0 {
            Vec::new()
        } else {
            // SAFETY: each map's live_slots contains the declared readable entries.
            let source_slots = unsafe {
                std::slice::from_raw_parts(source.live_slots, source.live_slot_count as usize)
            };
            let mut copied_slots = Vec::new();
            copied_slots
                .try_reserve_exact(source_slots.len())
                .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            copied_slots.extend_from_slice(source_slots);
            copied_slots
        };
        safepoints.push(NativeSafepointMap {
            id: source.safepoint_id,
            live_slots,
        });
    }
    let result = NativeFrameDescriptor {
        function_id: descriptor.function_id,
        root_slot_count: descriptor.root_slot_count,
        safepoints,
    };
    result
        .validate()
        .map_err(|_| OgmaStatus::INVALID_ARGUMENT)?;
    Ok(result)
}

unsafe fn collect_native_root_values(
    runtime: &OgmaRuntime,
    host_context: &HostCallContext<'_>,
    context: OgmaContextHandle,
    roots: *const OgmaNativeRootSlotV1,
    roots_len: usize,
    expected_slots: &[u32],
) -> Result<Vec<(u32, Value)>, OgmaStatus> {
    if roots_len != expected_slots.len()
        || roots_len > MAX_NATIVE_ROOT_SLOTS
        || (roots_len != 0 && roots.is_null())
    {
        return Err(OgmaStatus::INVALID_ARGUMENT);
    }
    let source = if roots_len == 0 {
        &[][..]
    } else {
        // SAFETY: caller provides a readable root-slot array for roots_len entries.
        unsafe { std::slice::from_raw_parts(roots, roots_len) }
    };
    let mut values = Vec::new();
    values
        .try_reserve_exact(roots_len)
        .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
    for (entry, expected_slot) in source.iter().zip(expected_slots) {
        if entry.reserved != 0 || entry.slot != *expected_slot {
            return Err(OgmaStatus::INVALID_ARGUMENT);
        }
        let value = runtime
            .resolve_temp_handle(host_context, context, entry.value)
            .map_err(|_| OgmaStatus::STALE_HANDLE)?;
        // The root map describes live boxed SSA values, not a promise that
        // every value is a GC cell. The shared Heap traces only Values whose
        // tagged representation carries a managed reference; immediate
        // Number/Boolean/null/undefined values remain valid live slots too.
        values.push((entry.slot, value));
    }
    Ok(values)
}

fn native_heap_status(error: HeapError) -> OgmaStatus {
    match error {
        HeapError::WrongHeap | HeapError::StaleReference | HeapError::StaleHostHandle => {
            OgmaStatus::STALE_HANDLE
        }
        HeapError::InvalidNativeRootMap | HeapError::InvalidNativeFrame => {
            OgmaStatus::INVALID_ARGUMENT
        }
        HeapError::ReferenceRequired => OgmaStatus::TYPE_MISMATCH,
        HeapError::RootStackOrder => OgmaStatus::BUSY,
        _ => OgmaStatus::INTERNAL_ERROR,
    }
}

/// Enters a native shadow-root frame using a copied, validated descriptor.
///
/// # Safety
/// runtime/context must identify the active callback. descriptor, its safepoint
/// array and nested live-slot arrays must be readable for this call. roots must
/// exactly match the entry map and out_frame must be writable and aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_enter(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    descriptor: *const OgmaNativeFrameDescriptorV1,
    entry_safepoint: u32,
    roots: *const OgmaNativeRootSlotV1,
    roots_len: usize,
    out_frame: *mut OgmaNativeFrameHandle,
) -> OgmaStatus {
    if context.is_null() || out_frame.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides a readable active Context handle.
        let context = unsafe { *context };
        // SAFETY: supplied by the active callback and validated by the boundary.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        // SAFETY: caller provides descriptor memory for this call.
        let descriptor = unsafe { copy_native_frame_descriptor(descriptor)? };
        let expected = descriptor
            .safepoint(entry_safepoint)
            .ok_or(OgmaStatus::INVALID_ARGUMENT)?;
        // SAFETY: caller provides a readable root array.
        let values = unsafe {
            collect_native_root_values(runtime, host_context, context, roots, roots_len, expected)?
        };
        {
            let mut stacks = runtime.native_frame_stacks.borrow_mut();
            stacks
                .last_mut()
                .ok_or(OgmaStatus::BUSY)?
                .try_reserve(1)
                .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        }
        runtime
            .active_native_frames
            .borrow_mut()
            .try_reserve(1)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        let id = runtime.next_native_frame_id.get();
        let next_id = id.checked_add(1).ok_or(OgmaStatus::OUT_OF_RANGE)?;
        let handle = OgmaNativeFrameHandle {
            opaque: [
                runtime.runtime_id,
                context.opaque[1],
                id,
                1,
                NATIVE_ROOT_PROTOCOL_VERSION as u64,
            ],
        };
        let function_id = descriptor.function_id;
        let token = host_context
            .enter_native_frame(descriptor, entry_safepoint, &values)
            .map_err(native_heap_status)?;
        let execution_frame = match host_context.push_native_execution_frame(function_id, token) {
            Ok(frame) => frame,
            Err(_) => {
                let _ = host_context.leave_native_frame(token);
                return Err(OgmaStatus::INTERNAL_ERROR);
            }
        };
        runtime.active_native_frames.borrow_mut().insert(
            handle,
            ActiveNativeFrame {
                token,
                execution_frame,
                #[cfg(any(debug_assertions, feature = "debugger"))]
                function_id,
            },
        );
        runtime
            .native_frame_stacks
            .borrow_mut()
            .last_mut()
            .ok_or(OgmaStatus::BUSY)?
            .push(handle);
        runtime.next_native_frame_id.set(next_id);
        // SAFETY: caller supplied writable output storage.
        unsafe { out_frame.write(handle) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Publishes precise roots at a native safepoint before any collection-capable operation.
///
/// # Safety
/// runtime/context identify the active callback; roots is readable for roots_len
/// entries and frame is a live handle created in this callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_safepoint(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
    safepoint: u32,
    flags: u32,
    roots: *const OgmaNativeRootSlotV1,
    roots_len: usize,
) -> OgmaStatus {
    if context.is_null() || frame.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and frame handles.
        let context = unsafe { *context };
        let frame = unsafe { *frame };
        if flags & !NATIVE_SAFEPOINT_COLLECT != 0 {
            return Err(OgmaStatus::INVALID_ARGUMENT);
        }
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        require_top_native_frame(runtime, frame)?;
        let state = runtime
            .active_native_frames
            .borrow()
            .get(&frame)
            .copied()
            .ok_or(OgmaStatus::STALE_HANDLE)?;
        let values = {
            let expected = host_context
                .native_safepoint_slots(state.token, safepoint)
                .map_err(native_heap_status)?;
            // SAFETY: caller provides a readable root array.
            unsafe {
                collect_native_root_values(
                    runtime,
                    host_context,
                    context,
                    roots,
                    roots_len,
                    expected,
                )?
            }
        };
        host_context
            .publish_native_safepoint(state.token, safepoint, &values)
            .map_err(native_heap_status)?;
        if flags & NATIVE_SAFEPOINT_COLLECT != 0 {
            host_context
                .collect()
                .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        }
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Publishes an exact native root map and polls the shared execution budget.
///
/// The helper accounts the completed canonical Core IR work units against the
/// same fuel, cancellation token and monotonic deadline used by interpreter
/// dispatch and re-entrant calls. A reported work chunk may not exceed the
/// active execution's configured interrupt polling interval.
///
/// # Safety
/// runtime/context/frame must identify the active owner-thread callback and
/// frame must be its top native frame. roots must contain exactly the entries
/// declared by the selected safepoint and be readable for roots_len entries.
/// out_interruption must point to writable, aligned u32 storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_poll(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
    safepoint: u32,
    roots: *const OgmaNativeRootSlotV1,
    roots_len: usize,
    completed_work_units: u64,
    will_continue: u32,
    out_interruption: *mut u32,
) -> OgmaStatus {
    if context.is_null() || frame.is_null() || out_interruption.is_null() || will_continue > 1 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and frame handles.
        let context = unsafe { *context };
        let frame = unsafe { *frame };
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        require_top_native_frame(runtime, frame)?;
        let native_frame = runtime
            .active_native_frames
            .borrow()
            .get(&frame)
            .copied()
            .ok_or(OgmaStatus::STALE_HANDLE)?;
        let values = {
            let expected = host_context
                .native_safepoint_slots(native_frame.token, safepoint)
                .map_err(native_heap_status)?;
            // SAFETY: caller supplies an exact, readable root-slot array.
            unsafe {
                collect_native_root_values(
                    runtime,
                    host_context,
                    context,
                    roots,
                    roots_len,
                    expected,
                )?
            }
        };
        host_context
            .publish_native_safepoint(native_frame.token, safepoint, &values)
            .map_err(native_heap_status)?;
        let reason = host_context
            .poll_native_execution(completed_work_units, will_continue != 0)
            .map_err(|_| OgmaStatus::OUT_OF_RANGE)?;
        let interruption = match reason {
            None => EXECUTION_INTERRUPTION_NONE,
            Some(ExecutionInterruption::FuelExhausted) => EXECUTION_INTERRUPTION_FUEL_EXHAUSTED,
            Some(ExecutionInterruption::Cancelled) => EXECUTION_INTERRUPTION_CANCELLED,
            Some(ExecutionInterruption::DeadlineExceeded) => {
                EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED
            }
        };
        // SAFETY: caller supplied writable output storage.
        unsafe { out_interruption.write(interruption) };
        #[cfg(any(debug_assertions, feature = "debugger"))]
        if reason.is_none() {
            host_context
                .debug_native_safepoint_if_registered(native_frame.function_id, safepoint)
                .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        }
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Publishes an exact native root map, charges the shared execution budget, then services
/// a debugger safe point when no execution interruption was requested.
///
/// The native offset is relative to the exact function whose OGM-65 descriptor was entered.
/// This API is available only in Debug/Development builds or when the embedding library is
/// explicitly built with the debugger feature. The feature bit is omitted from default
/// Release ABI negotiation. Pause is serviced only after the new root map is published and
/// completed work has been charged.
///
/// # Safety
/// runtime/context/frame must identify the active owner-thread callback and its top native
/// frame. roots must contain exactly the selected safepoint's live root slots and remain
/// readable for roots_len entries. out_interruption must be writable and aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_debug_poll(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
    safepoint: u32,
    roots: *const OgmaNativeRootSlotV1,
    roots_len: usize,
    completed_work_units: u64,
    will_continue: u32,
    native_offset: u32,
    out_interruption: *mut u32,
) -> OgmaStatus {
    #[cfg(not(any(debug_assertions, feature = "debugger")))]
    {
        let _ = (
            runtime,
            context,
            frame,
            safepoint,
            roots,
            roots_len,
            completed_work_units,
            will_continue,
            native_offset,
            out_interruption,
        );
        return OgmaStatus::UNSUPPORTED_FEATURE;
    }
    #[cfg(any(debug_assertions, feature = "debugger"))]
    {
        if context.is_null() || frame.is_null() || out_interruption.is_null() || will_continue > 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: caller supplies readable Context and frame handles.
            let context = unsafe { *context };
            let frame = unsafe { *frame };
            // SAFETY: supplied by the active callback.
            let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
            require_top_native_frame(runtime, frame)?;
            let native_frame = runtime
                .active_native_frames
                .borrow()
                .get(&frame)
                .copied()
                .ok_or(OgmaStatus::STALE_HANDLE)?;
            let values = {
                let expected = host_context
                    .native_safepoint_slots(native_frame.token, safepoint)
                    .map_err(native_heap_status)?;
                // SAFETY: caller supplies an exact, readable root-slot array.
                unsafe {
                    collect_native_root_values(
                        runtime,
                        host_context,
                        context,
                        roots,
                        roots_len,
                        expected,
                    )?
                }
            };
            host_context
                .publish_native_safepoint(native_frame.token, safepoint, &values)
                .map_err(native_heap_status)?;
            let reason = host_context
                .poll_native_execution(completed_work_units, will_continue != 0)
                .map_err(|_| OgmaStatus::OUT_OF_RANGE)?;
            let interruption = match reason {
                None => EXECUTION_INTERRUPTION_NONE,
                Some(ExecutionInterruption::FuelExhausted) => EXECUTION_INTERRUPTION_FUEL_EXHAUSTED,
                Some(ExecutionInterruption::Cancelled) => EXECUTION_INTERRUPTION_CANCELLED,
                Some(ExecutionInterruption::DeadlineExceeded) => {
                    EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED
                }
            };
            // SAFETY: caller supplied writable output storage.
            unsafe { out_interruption.write(interruption) };
            if reason.is_none() {
                host_context
                    .debug_native_safepoint(native_frame.function_id, safepoint, native_offset)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            Ok::<_, OgmaStatus>(())
        }));
        match result {
            Ok(Ok(())) => OgmaStatus::OK,
            Ok(Err(status)) => status,
            Err(_) => OgmaStatus::PANIC,
        }
    }
}

/// Leaves the top native frame and releases its shadow roots exactly once.
///
/// # Safety
/// runtime/context identify the active callback and frame is a live token
/// returned by ogma_native_frame_enter in this callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_leave(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
) -> OgmaStatus {
    if context.is_null() || frame.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and frame handles.
        let context = unsafe { *context };
        let frame = unsafe { *frame };
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        require_top_native_frame(runtime, frame)?;
        let state = runtime
            .active_native_frames
            .borrow()
            .get(&frame)
            .copied()
            .ok_or(OgmaStatus::STALE_HANDLE)?;
        host_context
            .validate_native_execution_frame(state.execution_frame)
            .map_err(|_| OgmaStatus::BUSY)?;
        host_context
            .leave_native_frame(state.token)
            .map_err(native_heap_status)?;
        host_context
            .pop_native_execution_frame(state.execution_frame)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        runtime.active_native_frames.borrow_mut().remove(&frame);
        runtime
            .native_frame_stacks
            .borrow_mut()
            .last_mut()
            .ok_or(OgmaStatus::BUSY)?
            .pop();
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Releases a callback-scoped value handle after the value has been copied into native roots.
///
/// # Safety
/// runtime/context identify the active callback and value belongs to that callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_release_value(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    value: *const OgmaHandle,
) -> OgmaStatus {
    if context.is_null() || value.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and value handles.
        let context = unsafe { *context };
        let value = unsafe { *value };
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let root = runtime
            .active_handles
            .borrow()
            .get(&value)
            .copied()
            .ok_or(OgmaStatus::STALE_HANDLE)?;
        let belongs_to_call = runtime
            .handle_frames
            .borrow()
            .last()
            .is_some_and(|handles| handles.contains(&value));
        if !belongs_to_call {
            return Err(OgmaStatus::STALE_HANDLE);
        }
        host_context
            .release_root(root)
            .map_err(|_| OgmaStatus::STALE_HANDLE)?;
        runtime.active_handles.borrow_mut().remove(&value);
        if let Some(handles) = runtime.handle_frames.borrow_mut().last_mut()
            && let Some(index) = handles.iter().position(|handle| *handle == value)
        {
            handles.remove(index);
        }
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Creates a callback-scoped handle for one boxed value in an active native frame slot.
///
/// This helper lets inspection tools verify that published roots remain
/// resolvable while native execution is paused or after a forced collection.
///
/// # Safety
/// runtime/context/frame identify the active callback and out_value is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_native_frame_retain_root(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
    slot: u32,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if context.is_null() || frame.is_null() || out_value.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and frame handles.
        let context = unsafe { *context };
        let frame = unsafe { *frame };
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        require_top_native_frame(runtime, frame)?;
        let state = runtime
            .active_native_frames
            .borrow()
            .get(&frame)
            .copied()
            .ok_or(OgmaStatus::STALE_HANDLE)?;
        let value = host_context
            .native_frame_root(state.token, slot)
            .map_err(native_heap_status)?;
        let handle = runtime
            .create_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_value.write(handle) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Converts an interpreter boundary failure to its transport status.
///
/// JavaScript Throw completions are deliberately not accepted here: they are
/// returned through OgmaExecutionCompletionV1 with OGMA_STATUS_OK.
fn interpreter_error_to_status(error: InterpreterError) -> OgmaStatus {
    match error {
        InterpreterError::ReentrantCallUnavailable | InterpreterError::CallDepthExceeded { .. } => {
            OgmaStatus::REENTRANCY_LIMIT
        }
        InterpreterError::HostRuntimeMismatch => OgmaStatus::STALE_HANDLE,
        InterpreterError::HostCallbackPanicked => OgmaStatus::PANIC,
        InterpreterError::HostCallbackFailed => OgmaStatus::CALLBACK_ERROR,
        InterpreterError::InvalidHostCompletion => OgmaStatus::INVALID_COMPLETION,
        _ => OgmaStatus::INTERNAL_ERROR,
    }
}

fn host_error_to_status(error: HostError) -> OgmaStatus {
    match error {
        HostError::Denied | HostError::WrongRuntime => OgmaStatus::STALE_HANDLE,
        HostError::Panicked => OgmaStatus::PANIC,
        HostError::CallbackFailed => OgmaStatus::CALLBACK_ERROR,
        HostError::InvalidCompletion => OgmaStatus::INVALID_COMPLETION,
        HostError::Runtime(_) => OgmaStatus::INTERNAL_ERROR,
        HostError::Throw(_) => OgmaStatus::INVALID_COMPLETION,
    }
}

/// Returns the receiver supplied to the currently executing host callback.
///
/// The result is a callback-scoped opaque handle. It must be copied to a
/// native shadow-root frame before any later operation that may collect.
///
/// # Safety
/// runtime/context identify the active callback; out_value must be writable
/// and aligned for one OgmaHandle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_get_this_value(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if out_value.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: supplied by the active host callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = host_context.this_value();
        let handle = runtime
            .create_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller supplied writable output storage.
        unsafe { out_value.write(handle) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Calls a JavaScript Function from an active Rust/C host callback.
///
/// The callee, receiver and arguments are callback-scoped opaque handles from
/// this Runtime. The operation reuses the active module, host registry, Heap,
/// instruction fuel, cancellation/deadline and call-depth accounting. The
/// output is a separate completion record: JavaScript Throw is returned with
/// OGMA_STATUS_OK and must not be interpreted as an ABI transport failure.
///
/// Returned/throw values are callback-scoped handles. Native callers must
/// publish each retained live boxed value into its active native shadow-root
/// frame before another allocation, collection or reentrant call; the Heap
/// traces it only when the value carries a managed reference.
///
/// # Safety
/// runtime/context identify the active callback. arguments is readable for
/// arguments_len handles (or null when the length is zero), and out_completion
/// is writable and aligned for one OgmaExecutionCompletionV1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_call(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    callee: OgmaHandle,
    this_value: OgmaHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if out_completion.is_null()
        || arguments_len > MAX_C_CALLBACK_HANDLES
        || (arguments_len != 0 && arguments.is_null())
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: supplied by the active host callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let callee = runtime
            .resolve_temp_handle(host_context, context, callee)
            .map_err(host_error_to_status)?;
        if callee.value_type() != ValueType::Function {
            return Err(OgmaStatus::TYPE_MISMATCH);
        }
        let this_value = runtime
            .resolve_temp_handle(host_context, context, this_value)
            .map_err(host_error_to_status)?;
        let handles: &[OgmaHandle] = if arguments_len == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees this pointer is readable for the length.
            unsafe { std::slice::from_raw_parts(arguments, arguments_len) }
        };
        let mut values = Vec::new();
        values
            .try_reserve_exact(arguments_len)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        for handle in handles {
            values.push(
                runtime
                    .resolve_temp_handle(host_context, context, *handle)
                    .map_err(host_error_to_status)?,
            );
        }

        let completion = host_context
            .call_function(callee, this_value, &values)
            .map_err(interpreter_error_to_status)?;
        let mut result = OgmaExecutionCompletionV1 {
            struct_size: std::mem::size_of::<OgmaExecutionCompletionV1>() as u32,
            ..OgmaExecutionCompletionV1::default()
        };
        match completion {
            ExecutionCompletion::Return(value) => {
                result.kind = EXECUTION_COMPLETION_RETURN;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            ExecutionCompletion::Throw(value) => {
                result.kind = EXECUTION_COMPLETION_THROW;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            ExecutionCompletion::Interrupted(reason) => {
                result.kind = EXECUTION_COMPLETION_INTERRUPTED;
                result.interruption = match reason {
                    ExecutionInterruption::FuelExhausted => EXECUTION_INTERRUPTION_FUEL_EXHAUSTED,
                    ExecutionInterruption::Cancelled => EXECUTION_INTERRUPTION_CANCELLED,
                    ExecutionInterruption::DeadlineExceeded => {
                        EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED
                    }
                };
            }
        }
        // SAFETY: caller supplied writable output storage.
        unsafe { out_completion.write(result) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Invokes a statically linked host capability during an active C host callback.
///
/// This is additive ABI 1.8. The capability identity is the stable FNV-1a hash
/// of the exact registered UTF-8 capability name. Resolution happens only in
/// the active Context's existing HostFunctionRegistry; capability masks and
/// MAY_REENTER effects are revalidated for every call. Return, Throw and
/// Interrupted use the separate versioned completion record.
///
/// Arguments and returned/throw values are callback-scoped handles. Native
/// callers must publish retained managed values in their exact live root map
/// before another allocation, collection or reentrant call.
///
/// # Safety
/// runtime/context identify the active callback. arguments is readable for
/// arguments_len handles (or null when the length is zero), and out_completion
/// is writable and aligned for one OgmaExecutionCompletionV1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_host_call(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    capability_identity: u64,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if out_completion.is_null()
        || arguments_len > MAX_C_CALLBACK_HANDLES
        || (arguments_len != 0 && arguments.is_null())
        || capability_identity == 0
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: supplied by the active host callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let handles: &[OgmaHandle] = if arguments_len == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees this pointer is readable for the length.
            unsafe { std::slice::from_raw_parts(arguments, arguments_len) }
        };
        let mut values = Vec::new();
        values
            .try_reserve_exact(arguments_len)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        for handle in handles {
            values.push(
                runtime
                    .resolve_temp_handle(host_context, context, *handle)
                    .map_err(host_error_to_status)?,
            );
        }
        let completion = host_context
            .call_host_capability(capability_identity, &values)
            .map_err(host_error_to_status)?;
        let mut result = OgmaExecutionCompletionV1 {
            struct_size: std::mem::size_of::<OgmaExecutionCompletionV1>() as u32,
            ..OgmaExecutionCompletionV1::default()
        };
        match completion {
            HostCallCompletion::Normal(value) => {
                result.kind = EXECUTION_COMPLETION_RETURN;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            HostCallCompletion::Throw(value) => {
                result.kind = EXECUTION_COMPLETION_THROW;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            HostCallCompletion::Interrupted(reason) => {
                result.kind = EXECUTION_COMPLETION_INTERRUPTED;
                result.interruption = match reason {
                    ExecutionInterruption::FuelExhausted => EXECUTION_INTERRUPTION_FUEL_EXHAUSTED,
                    ExecutionInterruption::Cancelled => EXECUTION_INTERRUPTION_CANCELLED,
                    ExecutionInterruption::DeadlineExceeded => {
                        EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED
                    }
                };
            }
        }
        // SAFETY: caller supplied writable output storage.
        unsafe { out_completion.write(result) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Constructs a JavaScript Function during an active C host callback.
///
/// This is additive ABI 1.7. The constructor must be an ordinary or registered
/// host Function; non-constructable values and arrow functions produce a
/// JavaScript TypeError Throw completion. Its prototype is used for the new
/// instance, the constructor executes with that instance as this, and an
/// object/function return overrides the instance while a primitive return does
/// not. Return, Throw and Interrupted remain separate completion kinds.
///
/// Callee, arguments, and the completion value are callback-scoped handles.
/// Native callers must keep arguments in their exact live shadow-root map across
/// this call and publish any returned managed handle before another allocating
/// operation or collection.
///
/// # Safety
/// runtime/context identify the active callback. arguments is readable for
/// arguments_len handles (or null when the length is zero), and out_completion
/// is writable and aligned for one OgmaExecutionCompletionV1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_construct(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    constructor: OgmaHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if out_completion.is_null()
        || arguments_len > MAX_C_CALLBACK_HANDLES
        || (arguments_len != 0 && arguments.is_null())
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: supplied by the active host callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let constructor = runtime
            .resolve_temp_handle(host_context, context, constructor)
            .map_err(host_error_to_status)?;
        let handles: &[OgmaHandle] = if arguments_len == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees this pointer is readable for the length.
            unsafe { std::slice::from_raw_parts(arguments, arguments_len) }
        };
        let mut values = Vec::new();
        values
            .try_reserve_exact(arguments_len)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        for handle in handles {
            values.push(
                runtime
                    .resolve_temp_handle(host_context, context, *handle)
                    .map_err(host_error_to_status)?,
            );
        }

        let completion = match host_context.construct_function(constructor, &values) {
            Ok(completion) => completion,
            Err(InterpreterError::Runtime(HeapError::NotCallable)) => {
                // Non-constructable Function objects and non-Function values
                // are JavaScript TypeError completions, not transport failures.
                // Keep the distinction for native callers using try/catch.
                match host_context.type_error("value is not a constructor") {
                    HostError::Throw(value) => ExecutionCompletion::Throw(value),
                    error => return Err(host_error_to_status(error)),
                }
            }
            Err(error) => return Err(interpreter_error_to_status(error)),
        };
        let mut result = OgmaExecutionCompletionV1 {
            struct_size: std::mem::size_of::<OgmaExecutionCompletionV1>() as u32,
            ..OgmaExecutionCompletionV1::default()
        };
        match completion {
            ExecutionCompletion::Return(value) => {
                result.kind = EXECUTION_COMPLETION_RETURN;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            ExecutionCompletion::Throw(value) => {
                result.kind = EXECUTION_COMPLETION_THROW;
                result.value = runtime
                    .create_temp_handle(host_context, context, value)
                    .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
            }
            ExecutionCompletion::Interrupted(reason) => {
                result.kind = EXECUTION_COMPLETION_INTERRUPTED;
                result.interruption = match reason {
                    ExecutionInterruption::FuelExhausted => EXECUTION_INTERRUPTION_FUEL_EXHAUSTED,
                    ExecutionInterruption::Cancelled => EXECUTION_INTERRUPTION_CANCELLED,
                    ExecutionInterruption::DeadlineExceeded => {
                        EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED
                    }
                };
            }
        }
        // SAFETY: caller supplied writable output storage.
        unsafe { out_completion.write(result) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Creates a managed JavaScript Object during an active C host callback.
///
/// # Safety
/// runtime/context identify the active callback; out_value is writable and aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_create_object(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if context.is_null() || out_value.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides a readable active Context handle.
        let context = unsafe { *context };
        // SAFETY: supplied by the active callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = host_context
            .create_object()
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        let handle = runtime
            .create_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller supplied writable output storage.
        unsafe { out_value.write(handle) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

fn native_property_read_status(error: HeapError) -> OgmaStatus {
    match error {
        HeapError::NotObject | HeapError::InvalidObjectKind => OgmaStatus::TYPE_MISMATCH,
        other => native_heap_status(other),
    }
}

fn native_property_write_status(error: HeapError) -> OgmaStatus {
    match error {
        HeapError::NotObject | HeapError::InvalidObjectKind => OgmaStatus::TYPE_MISMATCH,
        other => native_heap_status(other),
    }
}

/// Reads a named JavaScript property through the active Runtime.
///
/// The key is UTF-8 text with an explicit byte length. The Runtime performs
/// ordinary property-key interning and prototype-chain lookup; native code
/// never reads managed object layouts directly. Accessor/Proxy/primitive
/// boxing support remains exactly that of the active Runtime object model.
///
/// # Safety
/// runtime and context identify the active owner-thread callback. object must
/// point to a readable callback-scoped handle, key_utf8 must point to key_len
/// readable bytes (or may be null only when key_len is zero), and out_value
/// must point to writable, properly aligned storage for one OgmaHandle. Keys
/// longer than MAX_C_PROPERTY_KEY_BYTES are rejected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_get_property(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    object: *const OgmaHandle,
    key_utf8: *const u8,
    key_len: usize,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if context.is_null()
        || object.is_null()
        || out_value.is_null()
        || key_len > MAX_C_PROPERTY_KEY_BYTES
        || (key_len != 0 && key_utf8.is_null())
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and object handle records.
        let context = unsafe { *context };
        let object_handle = unsafe { *object };
        let key_bytes: &[u8] = if key_len == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees the key buffer is readable for key_len bytes.
            unsafe { std::slice::from_raw_parts(key_utf8, key_len) }
        };
        let key = std::str::from_utf8(key_bytes).map_err(|_| OgmaStatus::INVALID_ARGUMENT)?;
        // SAFETY: supplied by the active callback and checked against the active Context.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let object = runtime
            .resolve_temp_handle(host_context, context, object_handle)
            .map_err(host_error_to_status)?;
        let value = host_context
            .read_property(object, key)
            .map_err(native_property_read_status)?;
        let handle = runtime
            .create_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_value.write(handle) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Writes a named JavaScript property through the active Runtime.
///
/// The helper uses the same property descriptor, prototype and mutation
/// semantics as the portable interpreter. The receiver and assigned value
/// remain callback-scoped opaque handles; native code never accesses object
/// layouts or property storage directly. The value handle is borrowed and is
/// not consumed by this operation.
///
/// # Safety
/// runtime/context identify the active owner-thread callback. object and
/// value point to readable callback-scoped handles. key_utf8 points to
/// key_len readable bytes (or may be null only when key_len is zero). Keys
/// longer than MAX_C_PROPERTY_KEY_BYTES are rejected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_set_property(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    object: *const OgmaHandle,
    value: *const OgmaHandle,
    key_utf8: *const u8,
    key_len: usize,
) -> OgmaStatus {
    if context.is_null()
        || object.is_null()
        || value.is_null()
        || key_len > MAX_C_PROPERTY_KEY_BYTES
        || (key_len != 0 && key_utf8.is_null())
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller provides readable Context and callback-scoped handle records.
        let context = unsafe { *context };
        let object_handle = unsafe { *object };
        let value_handle = unsafe { *value };
        let key_bytes: &[u8] = if key_len == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees the key buffer is readable for key_len bytes.
            unsafe { std::slice::from_raw_parts(key_utf8, key_len) }
        };
        let key = std::str::from_utf8(key_bytes).map_err(|_| OgmaStatus::INVALID_ARGUMENT)?;
        // SAFETY: supplied by the active callback and checked against the active Context.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let object = runtime
            .resolve_temp_handle(host_context, context, object_handle)
            .map_err(host_error_to_status)?;
        let value = runtime
            .resolve_temp_handle(host_context, context, value_handle)
            .map_err(host_error_to_status)?;
        host_context
            .write_property(object, key, value)
            .map_err(native_property_write_status)?;
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Runs a full Runtime collection during an active C host callback.
///
/// Callback argument handles and values created through the C helpers remain
/// rooted for the callback's lifetime and survive this collection.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context` must be its active Context handle. The call must occur on
/// the Runtime owner thread. The pointer must remain valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_collect_unrooted(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
) -> OgmaStatus {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the callback supplies its active Runtime and Context handles.
        let (_runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        host_context
            .collect()
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Creates a JavaScript Number during a C host callback.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context` must be its active Context handle. `out_value` must point
/// to writable, properly aligned storage for one `OgmaHandle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_create_number(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    number: f64,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if out_value.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = runtime
            .create_temp_handle(host_context, context, Value::number(number))
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_value.write(value) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Reads a JavaScript Number handle during a C host callback.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context`/ `value` must be handles from that callback. `out_number`
/// must point to writable, properly aligned storage for one `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_get_number(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    value: OgmaHandle,
    out_number: *mut f64,
) -> OgmaStatus {
    if out_number.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = runtime
            .resolve_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::STALE_HANDLE)?;
        let number = value.as_number().ok_or(OgmaStatus::TYPE_MISMATCH)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_number.write(number) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Creates a JavaScript Boolean during a C host callback.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context` must be its active Context handle. `out_value` must point
/// to writable, properly aligned storage for one `OgmaHandle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_create_boolean(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    boolean: u8,
    out_value: *mut OgmaHandle,
) -> OgmaStatus {
    if out_value.is_null() || boolean > 1 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = runtime
            .create_temp_handle(host_context, context, Value::boolean(boolean == 1))
            .map_err(|_| OgmaStatus::INTERNAL_ERROR)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_value.write(value) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Reads a JavaScript Boolean handle during a C host callback.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context`/ `value` must be handles from that callback. `out_boolean`
/// must point to writable, properly aligned storage for one `u8`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_get_boolean(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    value: OgmaHandle,
    out_boolean: *mut u8,
) -> OgmaStatus {
    if out_boolean.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = runtime
            .resolve_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::STALE_HANDLE)?;
        let boolean = value.as_boolean().ok_or(OgmaStatus::TYPE_MISMATCH)?;
        // SAFETY: caller provided writable output storage.
        unsafe { out_boolean.write(u8::from(boolean)) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Converts an integral JavaScript Number to i32 with range and fraction checks.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context`/ `value` must be handles from that callback. `out_integer`
/// must point to writable, properly aligned storage for one `i32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_get_i32(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    value: OgmaHandle,
    out_integer: *mut i32,
) -> OgmaStatus {
    if out_integer.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        let value = runtime
            .resolve_temp_handle(host_context, context, value)
            .map_err(|_| OgmaStatus::STALE_HANDLE)?;
        let number = value.as_number().ok_or(OgmaStatus::TYPE_MISMATCH)?;
        if !number.is_finite()
            || number.fract() != 0.0
            || number < f64::from(i32::MIN)
            || number > f64::from(i32::MAX)
        {
            return Err(OgmaStatus::OUT_OF_RANGE);
        }
        // SAFETY: caller provided writable output storage.
        unsafe { out_integer.write(number as i32) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

/// Sums a borrowed array of JavaScript Number handles during a C callback.
///
/// # Safety
///
/// `runtime` must be a live Runtime pointer passed to the current callback,
/// and `context` and all non-null `handles` entries must be handles from that
/// callback. When `count` is non-zero, `handles` must be readable for
/// `count` elements. `out_sum` must point to writable, properly aligned
/// storage for one `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ogma_context_sum_numbers(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    handles: *const OgmaHandle,
    count: usize,
    out_sum: *mut f64,
) -> OgmaStatus {
    if out_sum.is_null() || (count != 0 && handles.is_null()) || count > MAX_C_CALLBACK_HANDLES {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: runtime/context are supplied by the active C callback.
        let (runtime, host_context) = unsafe { active_c_host_context(runtime, context)? };
        // SAFETY: the caller supplies a readable array for count elements.
        let handles = if count == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(handles, count) }
        };
        let mut sum = 0.0;
        for handle in handles {
            let value = runtime
                .resolve_temp_handle(host_context, context, *handle)
                .map_err(|_| OgmaStatus::STALE_HANDLE)?;
            sum += value.as_number().ok_or(OgmaStatus::TYPE_MISMATCH)?;
        }
        // SAFETY: caller provided writable output storage.
        unsafe { out_sum.write(sum) };
        Ok::<_, OgmaStatus>(())
    }));
    match result {
        Ok(Ok(())) => OgmaStatus::OK,
        Ok(Err(status)) => status,
        Err(_) => OgmaStatus::PANIC,
    }
}

type RustHostCallback = dyn for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
    + 'static;
type AsyncRustHostCallback = dyn for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
    + 'static;

#[derive(Clone)]
enum HostHandler {
    Rust(Rc<RustHostCallback>),
    RustAsync(Rc<AsyncRustHostCallback>),
    C(CHostHandler),
}

#[derive(Clone, Copy)]
struct CHostHandler {
    abi_minor: u16,
    signature: u32,
    signature_id: u64,
    effects: u32,
    generic_callback: OgmaHostCallback,
    primitive_f64_thunk: Option<OgmaPrimitiveF64Thunk>,
    number_handle_f64_thunk: Option<OgmaNumberHandleF64Thunk>,
    user_data: *mut c_void,
}

#[derive(Clone)]
struct RegisteredHostFunction {
    descriptor: HostFunctionDescriptor,
    handler: HostHandler,
}

struct HostSlotCell {
    generation: u32,
    registered: Option<RegisteredHostFunction>,
}

#[derive(Default)]
struct RegistryState {
    slots: Vec<HostSlotCell>,
    by_id: HashMap<u64, usize>,
    by_name: HashMap<String, usize>,
    by_capability_identity: HashMap<u64, usize>,
    native_f64_by_function: HashMap<String, RegisteredNativeF64Function>,
    table_version: u64,
}

struct RegistryInner {
    id: u64,
    owner_thread: ThreadId,
    state: RefCell<RegistryState>,
    active_dispatches: Cell<u32>,
    capabilities: Cell<u64>,
    _thread_affinity: PhantomData<Rc<()>>,
}

/// Cloneable, owner-thread typed host-function registry.
///
pub(crate) struct QueuedPromiseReaction {
    callback: Option<HostHandle>,
    argument: HostHandle,
    child: HostHandle,
    rejected: bool,
    accounting: ogma_runtime::ExternalMemoryCharge,
}

/// Static descriptor for one application-linked scalar Number/F64 native function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeF64FunctionDescriptor {
    /// Stable Core IR function identity used by the VM call dispatcher.
    pub function_id: String,
    /// Source-level function name for diagnostics and the mixed execution stack.
    pub function_name: String,
    /// Exact number of Number arguments required by the native entry.
    pub argument_count: usize,
    /// Maximum logical work units between Runtime polls for the polling ABI; total
    /// compiler-accounted work for the legacy one-shot ABI.
    pub work_units: u64,
    /// Stable function-local OGM-65 entry safepoint ID.
    pub entry_safepoint_id: u32,
    /// Stable function-local OGM-65 safepoint IDs emitted by the polling-aware object.
    ///
    /// Version-1 polling entries use only the entry ID. Debug-capable version-2
    /// entries provide every entry, CFG-edge and return poll ID from the verified
    /// Core IR native frame plan.
    pub safepoint_ids: Vec<u32>,
    /// Optional OGM-69 metadata registered into DebuggerSession before debug execution.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    pub native_debug_function: Option<NativeDebugFunction>,
}

impl NativeF64FunctionDescriptor {
    /// Creates a descriptor; registration performs all fail-closed validation.
    #[must_use]
    pub fn new(
        function_id: impl Into<String>,
        function_name: impl Into<String>,
        argument_count: usize,
        work_units: u64,
    ) -> Self {
        Self {
            function_id: function_id.into(),
            function_name: function_name.into(),
            argument_count,
            work_units,
            entry_safepoint_id: 0,
            safepoint_ids: vec![0],
            #[cfg(any(debug_assertions, feature = "debugger"))]
            native_debug_function: None,
        }
    }

    /// Attaches the verified OGM-69 source ranges and exact OGM-65 poll offsets to this entry.
    ///
    /// The embedding Host registers this metadata into each DebuggerSession before
    /// activation. A v2 native entry without this metadata is kept portable while debugging.
    #[cfg(any(debug_assertions, feature = "debugger"))]
    #[must_use]
    pub fn with_native_debug_function(mut self, function: NativeDebugFunction) -> Self {
        self.native_debug_function = Some(function);
        self
    }

    /// Adds the exact verified OGM-65 entry and poll IDs used by a version-2 polling entry.
    ///
    /// IDs must be strictly increasing. The entry ID must occur in the list and is
    /// polled first; Runtime registration revalidates the complete map.
    #[must_use]
    pub fn with_safepoint_ids(
        mut self,
        entry_safepoint_id: u32,
        mut safepoint_ids: Vec<u32>,
    ) -> Self {
        safepoint_ids.sort_unstable();
        self.entry_safepoint_id = entry_safepoint_id;
        self.safepoint_ids = safepoint_ids;
        self
    }

    /// Returns the stable numeric identity shared with NativeDebugFunction metadata.
    #[must_use]
    pub fn native_function_identity(&self) -> u64 {
        stable_native_function_identity(&self.function_id)
    }
}

/// Status returned by a generated polling-aware native F64 entry.
pub const NATIVE_F64_ENTRY_RETURNED: u32 = 0;
/// The shared instruction/fuel budget interrupted a native F64 entry.
pub const NATIVE_F64_ENTRY_FUEL_EXHAUSTED: u32 = 1;
/// The shared cancellation token interrupted a native F64 entry.
pub const NATIVE_F64_ENTRY_CANCELLED: u32 = 2;
/// The shared deadline interrupted a native F64 entry.
pub const NATIVE_F64_ENTRY_DEADLINE_EXCEEDED: u32 = 3;
/// The generated entry violated the polling contract or the poll callback failed.
pub const NATIVE_F64_ENTRY_POLL_FAILED: u32 = 4;

/// Version-1 C callback type for generated polling-aware native F64 entries.
pub type NativeF64PollCallback = unsafe extern "C" fn(*mut c_void, u64, u32) -> u32;

/// Version-2 C callback type that also publishes the exact OGM-65 safepoint ID.
pub type NativeF64DebugPollCallback = unsafe extern "C" fn(*mut c_void, u32, u64, u32) -> u32;

type NativeF64Callback = dyn Fn(&[f64]) -> f64 + 'static;
type NativeF64PollingCallback = dyn Fn(&mut NativeF64ExecutionContext, &[f64]) -> Result<HostCallCompletion, HostError>
    + 'static;

#[derive(Clone)]
enum RegisteredNativeF64Callback {
    /// Legacy one-shot entry; its fixed work bound is charged when it returns.
    Complete(Rc<NativeF64Callback>),
    /// Version-1 generated entry with budget/cancellation polls but no source debug IDs.
    Polling(Rc<NativeF64PollingCallback>),
    /// Version-2 generated entry with exact OGM-65 safepoint IDs for native debugging.
    DebugPolling(Rc<NativeF64PollingCallback>),
}

#[derive(Clone)]
struct RegisteredNativeF64Function {
    descriptor: NativeF64FunctionDescriptor,
    callback: RegisteredNativeF64Callback,
}

/// Synchronous, callback-scoped access to the active native F64 execution budget.
///
/// The value is created by the embedding Runtime immediately before calling a
/// registered polling-aware native entry. Its opaque pointer is valid only until
/// that entry returns, on the current owner thread. Generated code must not retain
/// it, transfer it to another thread, or call the poll callback after returning.
pub struct NativeF64ExecutionContext {
    host_context: *mut c_void,
    native_frame: NativeFrameToken,
    maximum_work_units: u64,
    function_identity: u64,
    debugger_attached: bool,
    entry_safepoint_id: u32,
    allowed_safepoints: Vec<u32>,
    entry_poll_seen: bool,
    final_poll_seen: bool,
    last_poll_status: u32,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl NativeF64ExecutionContext {
    fn new(
        context: &mut HostCallContext<'_>,
        native_frame: NativeFrameToken,
        maximum_work_units: u64,
        function_identity: u64,
        debugger_attached: bool,
        entry_safepoint_id: u32,
        allowed_safepoints: Vec<u32>,
    ) -> Self {
        Self {
            host_context: (context as *mut HostCallContext<'_>).cast(),
            native_frame,
            maximum_work_units,
            function_identity,
            debugger_attached,
            entry_safepoint_id,
            allowed_safepoints,
            entry_poll_seen: false,
            final_poll_seen: false,
            last_poll_status: NATIVE_F64_ENTRY_POLL_FAILED,
            _thread_affinity: PhantomData,
        }
    }

    /// Returns the poll callback that generated code must call at function entry,
    /// after each bounded CFG block/edge, and before a normal return.
    #[must_use]
    pub const fn poll_callback() -> NativeF64PollCallback {
        native_f64_poll_callback
    }

    /// Returns the version-2 poll callback that carries exact OGM-65 safepoint IDs.
    #[must_use]
    pub const fn debug_poll_callback() -> NativeF64DebugPollCallback {
        native_f64_debug_poll_callback
    }

    /// Indicates whether this entry is executing inside an active DebuggerSession.
    #[must_use]
    pub const fn debugger_attached(&self) -> bool {
        self.debugger_attached
    }

    /// Returns this callback-scoped context as opaque C user data.
    ///
    /// # Safety
    ///
    /// The pointer may be passed only to the poll callback returned by
    /// [`Self::poll_callback`] and only during the synchronous native entry that
    /// received it. It must not be stored or used after that entry returns.
    #[must_use]
    pub unsafe fn as_opaque_ptr(&mut self) -> *mut c_void {
        (self as *mut Self).cast()
    }

    /// Validates the native entry's terminal status and converts it to a Runtime
    /// completion. A normal return is accepted only after an entry poll and a final
    /// `will_continue = 0` poll; an interruption is accepted only when it matches
    /// the exact interruption returned by the most recent poll.
    pub fn finish_entry(&self, status: u32, value: f64) -> Result<HostCallCompletion, HostError> {
        if !self.entry_poll_seen || self.host_context.is_null() {
            return Err(HostError::CallbackFailed);
        }
        match status {
            NATIVE_F64_ENTRY_RETURNED
                if self.final_poll_seen && self.last_poll_status == NATIVE_F64_ENTRY_RETURNED =>
            {
                Ok(HostCallCompletion::Normal(Value::number(value)))
            }
            NATIVE_F64_ENTRY_FUEL_EXHAUSTED
            | NATIVE_F64_ENTRY_CANCELLED
            | NATIVE_F64_ENTRY_DEADLINE_EXCEEDED
                if self.last_poll_status == status && !self.final_poll_seen =>
            {
                let interruption = match status {
                    NATIVE_F64_ENTRY_FUEL_EXHAUSTED => ExecutionInterruption::FuelExhausted,
                    NATIVE_F64_ENTRY_CANCELLED => ExecutionInterruption::Cancelled,
                    NATIVE_F64_ENTRY_DEADLINE_EXCEEDED => ExecutionInterruption::DeadlineExceeded,
                    _ => unreachable!("status was checked above"),
                };
                Ok(HostCallCompletion::Interrupted(interruption))
            }
            _ => Err(HostError::CallbackFailed),
        }
    }

    fn poll(&mut self, completed_work_units: u64, will_continue: u32) -> u32 {
        self.poll_internal(0, completed_work_units, will_continue, false)
    }

    fn poll_with_safepoint(
        &mut self,
        safepoint_id: u32,
        completed_work_units: u64,
        will_continue: u32,
    ) -> u32 {
        self.poll_internal(safepoint_id, completed_work_units, will_continue, true)
    }

    fn poll_internal(
        &mut self,
        safepoint_id: u32,
        completed_work_units: u64,
        will_continue: u32,
        service_debugger: bool,
    ) -> u32 {
        if self.host_context.is_null()
            || will_continue > 1
            || self.final_poll_seen
            || self
                .allowed_safepoints
                .binary_search(&safepoint_id)
                .is_err()
        {
            return NATIVE_F64_ENTRY_POLL_FAILED;
        }
        if !self.entry_poll_seen {
            if safepoint_id != self.entry_safepoint_id
                || completed_work_units != 0
                || will_continue != 1
            {
                return NATIVE_F64_ENTRY_POLL_FAILED;
            }
            self.entry_poll_seen = true;
        } else if completed_work_units == 0 || completed_work_units > self.maximum_work_units {
            return NATIVE_F64_ENTRY_POLL_FAILED;
        }

        // SAFETY: the Runtime callback owns this HostCallContext for the complete
        // synchronous native entry; the opaque pointer cannot outlive that call.
        let context = unsafe { &mut *self.host_context.cast::<HostCallContext<'_>>() };
        if context
            .publish_native_safepoint(self.native_frame, safepoint_id, &[])
            .is_err()
        {
            self.last_poll_status = NATIVE_F64_ENTRY_POLL_FAILED;
            return self.last_poll_status;
        }
        let interruption = context.poll_native_execution(completed_work_units, will_continue != 0);
        self.last_poll_status = match interruption {
            Ok(None) => NATIVE_F64_ENTRY_RETURNED,
            Ok(Some(ExecutionInterruption::FuelExhausted)) => NATIVE_F64_ENTRY_FUEL_EXHAUSTED,
            Ok(Some(ExecutionInterruption::Cancelled)) => NATIVE_F64_ENTRY_CANCELLED,
            Ok(Some(ExecutionInterruption::DeadlineExceeded)) => NATIVE_F64_ENTRY_DEADLINE_EXCEEDED,
            Err(_) => NATIVE_F64_ENTRY_POLL_FAILED,
        };
        #[cfg(any(debug_assertions, feature = "debugger"))]
        if service_debugger
            && self.debugger_attached
            && self.last_poll_status == NATIVE_F64_ENTRY_RETURNED
            && context
                .debug_native_safepoint_by_id(self.function_identity, safepoint_id)
                .is_err()
        {
            self.last_poll_status = NATIVE_F64_ENTRY_POLL_FAILED;
            return self.last_poll_status;
        }
        if will_continue == 0 && self.last_poll_status == NATIVE_F64_ENTRY_RETURNED {
            self.final_poll_seen = true;
        }
        self.last_poll_status
    }
}

unsafe extern "C" fn native_f64_poll_callback(
    user_data: *mut c_void,
    completed_work_units: u64,
    will_continue: u32,
) -> u32 {
    if user_data.is_null() {
        return NATIVE_F64_ENTRY_POLL_FAILED;
    }
    // SAFETY: the generated entry receives this exact stack-scoped context through
    // NativeF64ExecutionContext::as_opaque_ptr and calls the function synchronously.
    catch_unwind(AssertUnwindSafe(|| unsafe {
        (&mut *user_data.cast::<NativeF64ExecutionContext>())
            .poll(completed_work_units, will_continue)
    }))
    .unwrap_or(NATIVE_F64_ENTRY_POLL_FAILED)
}

/// Version-2 counterpart to the version-1 polling callback. The native object supplies
/// the exact function-local OGM-65 map ID at each entry/CFG/return polling site.
unsafe extern "C" fn native_f64_debug_poll_callback(
    user_data: *mut c_void,
    safepoint_id: u32,
    completed_work_units: u64,
    will_continue: u32,
) -> u32 {
    if user_data.is_null() {
        return NATIVE_F64_ENTRY_POLL_FAILED;
    }
    // SAFETY: the generated entry receives this exact stack-scoped context through
    // NativeF64ExecutionContext::as_opaque_ptr and calls the function synchronously.
    catch_unwind(AssertUnwindSafe(|| unsafe {
        (&mut *user_data.cast::<NativeF64ExecutionContext>()).poll_with_safepoint(
            safepoint_id,
            completed_work_units,
            will_continue,
        )
    }))
    .unwrap_or(NATIVE_F64_ENTRY_POLL_FAILED)
}

/// Registry lookups are snapshotted and all table borrows are released before
/// user code executes.
#[derive(Clone)]
pub struct HostFunctionRegistry {
    inner: Rc<RegistryInner>,
    abi_runtime: Rc<OgmaRuntime>,
    context_handle: OgmaContextHandle,
    heap_identity: u64,
    pending_promise_reactions: Rc<RefCell<VecDeque<QueuedPromiseReaction>>>,
    module_owners: Rc<RefCell<Vec<Rc<ExecutableModule>>>>,
    max_pending_jobs: Cell<usize>,
    async_tasks: Rc<RefCell<Weak<RefCell<AsyncTaskRegistry>>>>,
}

impl HostFunctionRegistry {
    /// Creates an independent empty host-function table.
    pub fn new(
        abi_runtime: Rc<OgmaRuntime>,
        context_handle: OgmaContextHandle,
        heap_identity: u64,
    ) -> Result<Self, HostRegistrationError> {
        let id = NEXT_REGISTRY_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| HostRegistrationError::RegistryIdentityExhausted)?;
        Ok(Self {
            inner: Rc::new(RegistryInner {
                id,
                owner_thread: thread::current().id(),
                state: RefCell::new(RegistryState::default()),
                active_dispatches: Cell::new(0),
                capabilities: Cell::new(0),
                _thread_affinity: PhantomData,
            }),
            abi_runtime,
            context_handle,
            heap_identity,
            pending_promise_reactions: Rc::new(RefCell::new(VecDeque::new())),
            module_owners: Rc::new(RefCell::new(Vec::new())),
            max_pending_jobs: Cell::new(1024),
            async_tasks: Rc::new(RefCell::new(Weak::new())),
        })
    }

    pub(crate) fn attach_async_tasks(&self, tasks: Weak<RefCell<AsyncTaskRegistry>>) {
        *self.async_tasks.borrow_mut() = tasks;
    }

    pub(crate) fn set_max_pending_jobs(&self, maximum: usize) {
        self.max_pending_jobs.set(maximum);
    }

    fn async_executor_available(&self) -> bool {
        self.async_tasks
            .borrow()
            .upgrade()
            .is_some_and(|tasks| tasks.borrow().has_executor())
    }

    fn async_task_capacity_reached(&self) -> bool {
        self.async_tasks
            .borrow()
            .upgrade()
            .is_none_or(|tasks| tasks.borrow().is_at_capacity())
    }

    fn register_module_owner(&self, module: Rc<ExecutableModule>) -> Result<(), HeapError> {
        let mut owners = self.module_owners.borrow_mut();
        if owners.iter().any(|owner| Rc::ptr_eq(owner, &module)) {
            return Ok(());
        }
        owners
            .try_reserve(1)
            .map_err(|_| HeapError::AllocationFailed)?;
        owners.push(module);
        Ok(())
    }

    fn unregister_module_owner(&self, module: &Rc<ExecutableModule>) {
        self.module_owners
            .borrow_mut()
            .retain(|owner| !Rc::ptr_eq(owner, module));
    }

    fn take_promise_reactions(&self) -> VecDeque<QueuedPromiseReaction> {
        std::mem::take(&mut *self.pending_promise_reactions.borrow_mut())
    }

    pub(crate) fn registry_id(&self) -> u64 {
        self.inner.id
    }

    pub(crate) fn validate_slot(
        &self,
        slot: HostFunctionSlot,
    ) -> Result<(), HostRegistrationError> {
        self.ensure_owner_thread()?;
        if slot.registry_id != self.inner.id {
            return Err(HostRegistrationError::StaleSlot);
        }
        let state = self.inner.state.borrow();
        let current = self.slot_for_index(&state, slot.slot_index as usize)?;
        if current == slot {
            Ok(())
        } else {
            Err(HostRegistrationError::StaleSlot)
        }
    }

    pub(crate) fn pending_promise_reaction_count(&self) -> usize {
        self.pending_promise_reactions.borrow().len()
    }

    fn cancel_promise_reactions(&self, heap: &mut Heap) -> Result<usize, HeapError> {
        let pending = self.take_promise_reactions();
        let count = pending.len();
        let mut first_error = None;
        for reaction in pending {
            if let Err(error) = release_queued_promise_reaction(heap, reaction) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(count), Err)
    }

    fn retain_promise_reaction(
        &self,
        heap: &mut Heap,
        reaction: PromiseReaction,
    ) -> Result<QueuedPromiseReaction, HostError> {
        let callback_value = if reaction.rejected {
            reaction.on_rejected
        } else {
            reaction.on_fulfilled
        };
        let accounting = heap
            .charge_external_memory(std::mem::size_of::<QueuedPromiseReaction>())
            .map_err(HostError::Runtime)?;
        let callback = match callback_value {
            Some(value) => match heap.retain_host_value(value) {
                Ok(root) => Some(root),
                Err(error) => {
                    let _ = heap.release_external_memory(accounting);
                    return Err(HostError::Runtime(error));
                }
            },
            None => None,
        };
        let argument = match heap.retain_host_value(reaction.argument) {
            Ok(root) => root,
            Err(error) => {
                if let Some(root) = callback {
                    let _ = heap.release_host_handle(root);
                }
                let _ = heap.release_external_memory(accounting);
                return Err(HostError::Runtime(error));
            }
        };
        let child = match heap.retain_host_value(reaction.child) {
            Ok(root) => root,
            Err(error) => {
                let _ = heap.release_host_handle(argument);
                if let Some(root) = callback {
                    let _ = heap.release_host_handle(root);
                }
                let _ = heap.release_external_memory(accounting);
                return Err(HostError::Runtime(error));
            }
        };
        Ok(QueuedPromiseReaction {
            callback,
            argument,
            child,
            rejected: reaction.rejected,
            accounting,
        })
    }

    fn queue_promise_reaction(
        &self,
        heap: &mut Heap,
        reaction: PromiseReaction,
    ) -> Result<(), HostError> {
        let mut queue = self.pending_promise_reactions.borrow_mut();
        let capacity = self.max_pending_jobs.get();
        if queue.len() >= capacity {
            return Err(HostError::CallbackFailed);
        }
        queue
            .try_reserve(1)
            .map_err(|_| HostError::Runtime(HeapError::AllocationFailed))?;
        let reaction = self.retain_promise_reaction(heap, reaction)?;
        queue.push_back(reaction);
        Ok(())
    }

    /// Retains one Promise settlement's reactions as a single FIFO batch.
    ///
    /// The batch occupies one scheduler queue slot. The pump dispatches each
    /// reaction separately, preserving registration order and its work budget.
    /// Individual callback, argument and child roots remain memory-accounted.
    pub(crate) fn queue_promise_reaction_batch(
        &self,
        heap: &mut Heap,
        reactions: Vec<PromiseReaction>,
    ) -> Result<VecDeque<QueuedPromiseReaction>, HostError> {
        let mut batch = VecDeque::new();
        batch
            .try_reserve(reactions.len())
            .map_err(|_| HostError::Runtime(HeapError::AllocationFailed))?;
        for reaction in reactions {
            match self.retain_promise_reaction(heap, reaction) {
                Ok(reaction) => batch.push_back(reaction),
                Err(error) => {
                    for retained in batch {
                        let _ = release_queued_promise_reaction(heap, retained);
                    }
                    return Err(error);
                }
            }
        }
        Ok(batch)
    }

    /// Updates the capabilities checked on every call through this registry.
    pub fn set_capabilities(&self, capabilities: u64) {
        self.inner.capabilities.set(capabilities);
    }

    /// Registers a generic Rust callback.
    ///
    /// The callback is cloned out of the registry before invocation. It may
    /// safely execute a nested module using HostCallContext::execute_nested.
    pub fn register<F>(
        &self,
        descriptor: HostFunctionDescriptor,
        callback: F,
    ) -> Result<HostFunctionSlot, HostRegistrationError>
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.validate_rust_descriptor(&descriptor, false)?;
        self.insert(descriptor, HostHandler::Rust(Rc::new(callback)))
    }

    /// Registers an asynchronous Rust callback that returns a JavaScript Promise.
    ///
    /// The Runtime must have a host-provided executor installed. The callback
    /// creates a pending Promise and returns an owned Rust future; completion
    /// is converted and settled only during an explicit PromiseJobs pump.
    pub fn register_async<F>(
        &self,
        descriptor: HostFunctionDescriptor,
        callback: F,
    ) -> Result<HostFunctionSlot, HostRegistrationError>
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
            + 'static,
    {
        self.validate_rust_descriptor(&descriptor, true)?;
        self.insert(descriptor, HostHandler::RustAsync(Rc::new(callback)))
    }

    /// Registers one immutable application-linked native F64 entry in this Context's registry.
    ///
    /// Entries are keyed by canonical Core IR function ID. The VM only calls them
    /// for ordinary calls with an undefined receiver and all-Number arguments.
    pub fn register_native_f64_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&[f64]) -> f64 + 'static,
    {
        self.ensure_owner_thread()?;
        if descriptor.function_id.is_empty()
            || descriptor.function_id.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_name.is_empty()
            || descriptor.function_name.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_id.as_bytes().contains(&0)
            || descriptor.function_name.as_bytes().contains(&0)
            || descriptor.argument_count > MAX_NATIVE_F64_ARGUMENTS
            || descriptor.work_units == 0
            || descriptor.work_units > MAX_NATIVE_F64_WORK_UNITS
        {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let mut state = self.inner.state.borrow_mut();
        if state
            .native_f64_by_function
            .contains_key(&descriptor.function_id)
        {
            return Err(HostRegistrationError::DuplicateFunctionId);
        }
        state.native_f64_by_function.insert(
            descriptor.function_id.clone(),
            RegisteredNativeF64Function {
                descriptor,
                callback: RegisteredNativeF64Callback::Complete(Rc::new(callback)),
            },
        );
        state.table_version = state.table_version.saturating_add(1);
        Ok(())
    }

    /// Registers a native F64 entry that polls the shared Runtime from generated code.
    ///
    /// The descriptor work bound is the maximum work units between any two native
    /// polls, not the total number of operations in the function. Generated code
    /// must invoke [`NativeF64ExecutionContext::poll_callback`] with `(0, 1)` at
    /// entry, a non-zero bounded work count at every CFG edge, and `(work, 0)` at
    /// normal return. Runtime-backed values are not permitted in this scalar profile.
    pub fn register_native_f64_polling_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&mut NativeF64ExecutionContext, &[f64]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.ensure_owner_thread()?;
        if descriptor.function_id.is_empty()
            || descriptor.function_id.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_name.is_empty()
            || descriptor.function_name.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_id.as_bytes().contains(&0)
            || descriptor.function_name.as_bytes().contains(&0)
            || descriptor.argument_count > MAX_NATIVE_F64_ARGUMENTS
            || descriptor.work_units == 0
            || descriptor.work_units > MAX_NATIVE_F64_WORK_UNITS
            || descriptor.safepoint_ids != [descriptor.entry_safepoint_id]
            || {
                #[cfg(any(debug_assertions, feature = "debugger"))]
                {
                    descriptor.native_debug_function.is_some()
                }
                #[cfg(not(any(debug_assertions, feature = "debugger")))]
                {
                    false
                }
            }
        {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let mut state = self.inner.state.borrow_mut();
        if state
            .native_f64_by_function
            .contains_key(&descriptor.function_id)
        {
            return Err(HostRegistrationError::DuplicateFunctionId);
        }
        state.native_f64_by_function.insert(
            descriptor.function_id.clone(),
            RegisteredNativeF64Function {
                descriptor,
                callback: RegisteredNativeF64Callback::Polling(Rc::new(callback)),
            },
        );
        state.table_version = state.table_version.saturating_add(1);
        Ok(())
    }

    /// Registers a version-2 native F64 entry whose polls carry exact OGM-65 safepoint IDs.
    ///
    /// The descriptor must contain a sorted, unique safepoint list that includes
    /// its declared entry safepoint ID. IDs are function-local and need not start at zero.
    /// The active DebuggerSession resolves each ID to a final linked native offset;
    /// unknown IDs fail closed and no machine offsets are inferred by the Runtime.
    pub fn register_native_f64_debug_polling_function<F>(
        &self,
        descriptor: NativeF64FunctionDescriptor,
        callback: F,
    ) -> Result<(), HostRegistrationError>
    where
        F: Fn(&mut NativeF64ExecutionContext, &[f64]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        self.ensure_owner_thread()?;
        if descriptor.function_id.is_empty()
            || descriptor.function_id.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_name.is_empty()
            || descriptor.function_name.len() > MAX_HOST_NAME_BYTES
            || descriptor.function_id.as_bytes().contains(&0)
            || descriptor.function_name.as_bytes().contains(&0)
            || descriptor.argument_count > MAX_NATIVE_F64_ARGUMENTS
            || descriptor.work_units == 0
            || descriptor.work_units > MAX_NATIVE_F64_WORK_UNITS
            || descriptor.safepoint_ids.is_empty()
            || descriptor.safepoint_ids.len() > MAX_NATIVE_SAFEPOINTS
            || !descriptor
                .safepoint_ids
                .contains(&descriptor.entry_safepoint_id)
            || descriptor
                .safepoint_ids
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || {
                #[cfg(any(debug_assertions, feature = "debugger"))]
                {
                    descriptor
                        .native_debug_function
                        .as_ref()
                        .is_some_and(|function| {
                            let function_safepoints = function
                                .safepoints
                                .iter()
                                .map(|point| point.safepoint_id)
                                .collect::<Vec<_>>();
                            function.function_id != descriptor.native_function_identity()
                                || function_safepoints != descriptor.safepoint_ids
                                || function
                                    .safepoints
                                    .iter()
                                    .any(|point| !point.expected_live_slots.is_empty())
                        })
                }
                #[cfg(not(any(debug_assertions, feature = "debugger")))]
                {
                    false
                }
            }
        {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let mut state = self.inner.state.borrow_mut();
        if state
            .native_f64_by_function
            .contains_key(&descriptor.function_id)
        {
            return Err(HostRegistrationError::DuplicateFunctionId);
        }
        state.native_f64_by_function.insert(
            descriptor.function_id.clone(),
            RegisteredNativeF64Function {
                descriptor,
                callback: RegisteredNativeF64Callback::DebugPolling(Rc::new(callback)),
            },
        );
        state.table_version = state.table_version.saturating_add(1);
        Ok(())
    }

    fn validate_rust_descriptor(
        &self,
        descriptor: &HostFunctionDescriptor,
        asynchronous: bool,
    ) -> Result<(), HostRegistrationError> {
        self.ensure_owner_thread()?;
        if descriptor.function_id == 0
            || descriptor.name.is_empty()
            || descriptor.name.len() > MAX_HOST_NAME_BYTES
            || descriptor.name.as_bytes().contains(&0)
            || descriptor.effects & !KNOWN_EFFECTS != 0
            || (descriptor.effects & EFFECT_MAY_SUSPEND != 0) != asynchronous
        {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        Ok(())
    }

    /// Registers a C-compatible host function using the canonical M0 ABI-v1 descriptor.
    ///
    /// The fixed-size inline name, signature identifiers, opaque callback
    /// handles and descriptor version are validated before publication.
    ///
    /// # Safety
    ///
    /// The generic callback and any selected typed thunk must remain valid
    /// until successful unregistration. user_data must remain valid for the
    /// same period. Callbacks must obey their declared C-unwind ABI.
    pub unsafe fn register_c(
        &self,
        descriptor: &OgmaHostFunctionDescriptor,
    ) -> Result<HostFunctionSlot, HostRegistrationError> {
        self.ensure_owner_thread()?;
        if descriptor.struct_size != std::mem::size_of::<OgmaHostFunctionDescriptor>() as u32
            || descriptor.descriptor_version != DESCRIPTOR_VERSION
            || descriptor.abi_major != ABI_VERSION
            || descriptor.abi_minor > ABI_MINOR
            || descriptor.reserved != 0
            || descriptor.reserved_name != 0
            || descriptor.reserved_effects != 0
            || descriptor.function_id == 0
            || descriptor.name_len == 0
            || usize::from(descriptor.name_len) > descriptor.name.len()
            || descriptor.effects & !KNOWN_EFFECTS != 0
            || (descriptor.effects & EFFECT_MAY_REENTER != 0 && descriptor.abi_minor < 2)
            || descriptor.effects & EFFECT_MAY_SUSPEND != 0
            || descriptor.generic_callback.is_none()
        {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let name_bytes = &descriptor.name[..usize::from(descriptor.name_len)];
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| HostRegistrationError::InvalidDescriptor)?;
        if name.as_bytes().contains(&0) {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let signature_valid = match descriptor.signature {
            SIGNATURE_GENERIC => {
                descriptor.signature_id == SIGNATURE_ID_GENERIC
                    && descriptor.primitive_f64_thunk.is_none()
                    && descriptor.number_handle_f64_thunk.is_none()
            }
            SIGNATURE_F64_BINARY => {
                descriptor.signature_id == SIGNATURE_ID_F64_BINARY
                    && descriptor.primitive_f64_thunk.is_some()
                    && descriptor.number_handle_f64_thunk.is_none()
                    && descriptor.effects & COMPLEX_EFFECTS == 0
            }
            SIGNATURE_NUMBER_HANDLE_BINARY => {
                descriptor.signature_id == SIGNATURE_ID_NUMBER_HANDLE_BINARY
                    && descriptor.primitive_f64_thunk.is_none()
                    && descriptor.number_handle_f64_thunk.is_some()
                    && descriptor.effects & COMPLEX_EFFECTS == 0
            }
            _ => false,
        };
        if !signature_valid {
            return Err(HostRegistrationError::InvalidDescriptor);
        }
        let rust_descriptor = HostFunctionDescriptor {
            function_id: descriptor.function_id,
            name: name.to_owned(),
            required_capabilities: descriptor.required_capabilities,
            effects: descriptor.effects,
        };
        let handler = HostHandler::C(CHostHandler {
            abi_minor: descriptor.abi_minor,
            signature: descriptor.signature,
            signature_id: descriptor.signature_id,
            effects: descriptor.effects,
            generic_callback: descriptor
                .generic_callback
                .ok_or(HostRegistrationError::InvalidDescriptor)?,
            primitive_f64_thunk: descriptor.primitive_f64_thunk,
            number_handle_f64_thunk: descriptor.number_handle_f64_thunk,
            user_data: descriptor.user_data,
        });
        self.insert(rust_descriptor, handler)
    }

    fn insert(
        &self,
        descriptor: HostFunctionDescriptor,
        handler: HostHandler,
    ) -> Result<HostFunctionSlot, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let mut state = self.inner.state.borrow_mut();
        if state.by_id.contains_key(&descriptor.function_id) {
            return Err(HostRegistrationError::DuplicateFunctionId);
        }
        if state.by_name.contains_key(&descriptor.name) {
            return Err(HostRegistrationError::DuplicateName);
        }
        let capability_identity = stable_host_capability_identity(&descriptor.name);
        if state
            .by_capability_identity
            .contains_key(&capability_identity)
        {
            return Err(HostRegistrationError::DuplicateCapabilityIdentity);
        }
        let index = match state
            .slots
            .iter()
            .position(|slot| slot.registered.is_none() && slot.generation != u32::MAX)
        {
            Some(index) => index,
            None => {
                state.slots.push(HostSlotCell {
                    generation: 1,
                    registered: None,
                });
                state.slots.len() - 1
            }
        };
        let generation = state.slots[index].generation;
        state.slots[index].registered = Some(RegisteredHostFunction {
            descriptor: descriptor.clone(),
            handler,
        });
        state.by_id.insert(descriptor.function_id, index);
        state.by_name.insert(descriptor.name, index);
        state
            .by_capability_identity
            .insert(capability_identity, index);
        state.table_version = state.table_version.saturating_add(1);
        Ok(HostFunctionSlot {
            registry_id: self.inner.id,
            slot_index: index as u32,
            slot_generation: generation,
            abi_major: ABI_VERSION,
            abi_minor: ABI_MINOR,
            _thread_affinity: PhantomData,
        })
    }

    /// Resolves a function name to its opaque table slot.
    pub fn resolve_name(&self, name: &str) -> Result<HostFunctionSlot, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let state = self.inner.state.borrow();
        let index = *state
            .by_name
            .get(name)
            .ok_or(HostRegistrationError::StaleSlot)?;
        self.slot_for_index(&state, index)
    }

    /// Resolves a stable host function ID to its opaque table slot.
    pub fn resolve_id(&self, function_id: u64) -> Result<HostFunctionSlot, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let state = self.inner.state.borrow();
        let index = *state
            .by_id
            .get(&function_id)
            .ok_or(HostRegistrationError::StaleSlot)?;
        self.slot_for_index(&state, index)
    }

    /// Removes a registration and invalidates the slot generation.
    ///
    /// Unregistration returns Busy while any callback from this registry is
    /// active, so host-owned user data cannot be freed during a callback.
    pub fn unregister(&self, slot: HostFunctionSlot) -> Result<(), HostRegistrationError> {
        self.ensure_owner_thread()?;
        if slot.registry_id != self.inner.id
            || slot.abi_major != ABI_VERSION
            || slot.abi_minor > ABI_MINOR
        {
            return Err(HostRegistrationError::StaleSlot);
        }
        if self.inner.active_dispatches.get() != 0 {
            return Err(HostRegistrationError::Busy);
        }
        let mut state = self.inner.state.borrow_mut();
        let cell = state
            .slots
            .get_mut(slot.slot_index as usize)
            .ok_or(HostRegistrationError::StaleSlot)?;
        if cell.generation != slot.slot_generation || cell.registered.is_none() {
            return Err(HostRegistrationError::StaleSlot);
        }
        let next_generation = cell
            .generation
            .checked_add(1)
            .ok_or(HostRegistrationError::GenerationExhausted)?;
        let entry = cell
            .registered
            .take()
            .ok_or(HostRegistrationError::StaleSlot)?;
        cell.generation = next_generation;
        state.by_id.remove(&entry.descriptor.function_id);
        state.by_name.remove(&entry.descriptor.name);
        state
            .by_capability_identity
            .remove(&stable_host_capability_identity(&entry.descriptor.name));
        state.table_version = state.table_version.saturating_add(1);
        Ok(())
    }

    /// Returns the structural version incremented by registration changes.
    #[must_use]
    pub fn table_version(&self) -> u64 {
        self.inner.state.borrow().table_version
    }

    fn ensure_owner_thread(&self) -> Result<(), HostRegistrationError> {
        if thread::current().id() == self.inner.owner_thread {
            Ok(())
        } else {
            Err(HostRegistrationError::WrongThread)
        }
    }

    fn slot_for_index(
        &self,
        state: &RegistryState,
        index: usize,
    ) -> Result<HostFunctionSlot, HostRegistrationError> {
        let cell = state
            .slots
            .get(index)
            .ok_or(HostRegistrationError::StaleSlot)?;
        if cell.registered.is_none() {
            return Err(HostRegistrationError::StaleSlot);
        }
        Ok(HostFunctionSlot {
            registry_id: self.inner.id,
            slot_index: index as u32,
            slot_generation: cell.generation,
            abi_major: ABI_VERSION,
            abi_minor: ABI_MINOR,
            _thread_affinity: PhantomData,
        })
    }

    fn snapshot(&self, name: &str) -> Result<RegisteredHostFunction, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let state = self.inner.state.borrow();
        let index = *state
            .by_name
            .get(name)
            .ok_or(HostRegistrationError::StaleSlot)?;
        state.slots[index]
            .registered
            .clone()
            .ok_or(HostRegistrationError::StaleSlot)
    }
    fn token_for_slot(
        &self,
        slot: HostFunctionSlot,
    ) -> Result<HostFunctionToken, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let token = HostFunctionToken::new(
            slot.registry_id,
            slot.slot_index,
            slot.slot_generation,
            slot.abi_major,
            slot.abi_minor,
        );
        self.snapshot_token(token)?;
        Ok(token)
    }

    fn snapshot_token(
        &self,
        token: HostFunctionToken,
    ) -> Result<RegisteredHostFunction, HostRegistrationError> {
        self.ensure_owner_thread()?;
        if token.registry_id() != self.inner.id
            || token.abi_major() != ABI_VERSION
            || token.abi_minor() > ABI_MINOR
        {
            return Err(HostRegistrationError::StaleSlot);
        }
        let state = self.inner.state.borrow();
        let cell = state
            .slots
            .get(token.slot_index() as usize)
            .ok_or(HostRegistrationError::StaleSlot)?;
        if cell.generation != token.slot_generation() {
            return Err(HostRegistrationError::StaleSlot);
        }
        cell.registered
            .clone()
            .ok_or(HostRegistrationError::StaleSlot)
    }

    fn dispatch_entry(
        &self,
        context: &mut HostCallContext<'_>,
        arguments: &[Value],
        entry: RegisteredHostFunction,
    ) -> Result<HostCallCompletion, HostError> {
        let missing = entry.descriptor.required_capabilities & !self.inner.capabilities.get();
        if missing != 0 {
            return throw_host_error(context, "Error: host capability denied");
        }
        match entry.handler {
            HostHandler::Rust(callback) => {
                match catch_unwind(AssertUnwindSafe(|| callback(context, arguments))) {
                    Ok(result) => result,
                    Err(_) => Err(HostError::Panicked),
                }
            }
            HostHandler::RustAsync(callback) => {
                if !self.async_executor_available() {
                    let reason = context
                        .create_string("Error: asynchronous host task executor is not configured")
                        .map_err(HostError::Runtime)?;
                    let promise = context
                        .create_rejected_promise(reason)
                        .map_err(HostError::Runtime)?;
                    return Ok(HostCallCompletion::Normal(promise));
                }
                if self.async_task_capacity_reached() {
                    let reason = context
                        .create_string("RangeError: asynchronous host task queue is full")
                        .map_err(HostError::Runtime)?;
                    let promise = context
                        .create_rejected_promise(reason)
                        .map_err(HostError::Runtime)?;
                    return Ok(HostCallCompletion::Normal(promise));
                }
                let call = match catch_unwind(AssertUnwindSafe(|| callback(context, arguments))) {
                    Ok(result) => result?,
                    Err(_) => return Err(HostError::Panicked),
                };
                let (promise, future) = call.into_parts();
                let tasks = self
                    .async_tasks
                    .borrow()
                    .upgrade()
                    .ok_or(HostError::CallbackFailed)?;
                tasks
                    .borrow_mut()
                    .register(context, promise, future, self.clone())?;
                Ok(HostCallCompletion::Normal(promise))
            }
            HostHandler::C(handler) => {
                let host_context = (context as *mut HostCallContext<'_>).cast::<c_void>();
                let _scope = self
                    .abi_runtime
                    .enter_call(host_context, self.context_handle)?;
                invoke_c_handler(
                    &self.abi_runtime,
                    self.context_handle,
                    context,
                    handler,
                    arguments,
                )
            }
        }
    }

    fn enter_dispatch(&self) -> Result<DispatchGuard, HostRegistrationError> {
        self.ensure_owner_thread()?;
        let active = self.inner.active_dispatches.get();
        let next = active.checked_add(1).ok_or(HostRegistrationError::Busy)?;
        self.inner.active_dispatches.set(next);
        Ok(DispatchGuard {
            inner: self.inner.clone(),
        })
    }
}

struct DispatchGuard {
    inner: Rc<RegistryInner>,
}

impl Drop for DispatchGuard {
    fn drop(&mut self) {
        self.inner
            .active_dispatches
            .set(self.inner.active_dispatches.get().saturating_sub(1));
    }
}

impl Host for HostFunctionRegistry {
    fn native_f64_debug_polling_enabled(&self, function_id: &str) -> bool {
        self.inner
            .state
            .borrow()
            .native_f64_by_function
            .get(function_id)
            .is_some_and(|entry| {
                matches!(entry.callback, RegisteredNativeF64Callback::DebugPolling(_)) && {
                    #[cfg(any(debug_assertions, feature = "debugger"))]
                    {
                        entry.descriptor.native_debug_function.is_some()
                    }
                    #[cfg(not(any(debug_assertions, feature = "debugger")))]
                    {
                        false
                    }
                }
            })
    }

    #[cfg(any(debug_assertions, feature = "debugger"))]
    fn register_native_debug_functions(
        &self,
        debugger: &mut DebuggerSession,
    ) -> Result<(), String> {
        let functions = self
            .inner
            .state
            .borrow()
            .native_f64_by_function
            .values()
            .filter_map(|entry| entry.descriptor.native_debug_function.clone())
            .collect::<Vec<_>>();
        for function in functions {
            debugger
                .register_native_debug_function(function)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn call_native_f64_with_context(
        &mut self,
        context: &mut HostCallContext<'_>,
        function_id: &str,
        arguments: &[Value],
    ) -> Result<Option<HostCallCompletion>, HostError> {
        let trace_native_dispatch = native_dispatch_trace_enabled();
        if context.heap_identity() != self.heap_identity {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=wrong_runtime",
                    function_id
                );
            }
            return Err(HostError::WrongRuntime);
        }
        if !context.this_value().is_undefined() {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=receiver_guard_miss",
                    function_id
                );
            }
            return Ok(None);
        }
        if arguments.len() > MAX_NATIVE_F64_ARGUMENTS {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=argument_limit_miss argument_count={}",
                    function_id,
                    arguments.len()
                );
            }
            return Ok(None);
        }
        let Some(entry) = self
            .inner
            .state
            .borrow()
            .native_f64_by_function
            .get(function_id)
            .cloned()
        else {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=unregistered_function",
                    function_id
                );
            }
            return Ok(None);
        };
        if arguments.len() != entry.descriptor.argument_count {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=arity_miss expected={} actual={}",
                    function_id,
                    entry.descriptor.argument_count,
                    arguments.len()
                );
            }
            return Ok(None);
        }
        if entry.descriptor.work_units > u64::from(context.options().interrupt_poll_interval) {
            // Reject before entering native code when the Runtime configures a
            // stricter poll window than the object's proven static work bound.
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=poll_window_miss work_units={} poll_interval={}",
                    function_id,
                    entry.descriptor.work_units,
                    context.options().interrupt_poll_interval
                );
            }
            return Ok(None);
        }
        let Some(numeric_arguments) = arguments
            .iter()
            .copied()
            .map(Value::as_number)
            .collect::<Option<Vec<_>>>()
        else {
            if trace_native_dispatch {
                println!(
                    "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=non_numeric_argument argument_types={:?}",
                    function_id,
                    arguments
                        .iter()
                        .map(|value| (*value).value_type())
                        .collect::<Vec<_>>()
                );
            }
            return Ok(None);
        };

        if trace_native_dispatch {
            println!(
                "OGMA_NATIVE_DISPATCH_DETAIL function_id={} registry_result=admitted function_name={} argument_count={} work_units={}",
                function_id,
                entry.descriptor.function_name,
                arguments.len(),
                entry.descriptor.work_units
            );
        }
        let _active = self.enter_dispatch().map_err(|_| HostError::Denied)?;
        let function_identity = stable_native_function_identity(function_id);
        let descriptor = NativeFrameDescriptor {
            function_id: function_identity,
            root_slot_count: 0,
            safepoints: entry
                .descriptor
                .safepoint_ids
                .iter()
                .copied()
                .map(|id| NativeSafepointMap {
                    id,
                    live_slots: Vec::new(),
                })
                .collect(),
        };
        let native_frame = context
            .enter_native_frame(descriptor, entry.descriptor.entry_safepoint_id, &[])
            .map_err(HostError::Runtime)?;
        let execution_frame =
            match context.push_native_execution_frame(function_identity, native_frame) {
                Ok(frame) => frame,
                Err(_) => {
                    context
                        .leave_native_frame(native_frame)
                        .map_err(HostError::Runtime)?;
                    return Err(HostError::CallbackFailed);
                }
            };

        let invocation = catch_unwind(AssertUnwindSafe(|| match &entry.callback {
            RegisteredNativeF64Callback::Complete(callback) => {
                let value = callback(&numeric_arguments);
                context
                    .poll_native_execution(entry.descriptor.work_units, false)
                    .map(|interruption| {
                        interruption.map_or(
                            HostCallCompletion::Normal(Value::number(value)),
                            HostCallCompletion::Interrupted,
                        )
                    })
                    .map_err(|_| HostError::CallbackFailed)
            }
            RegisteredNativeF64Callback::Polling(callback)
            | RegisteredNativeF64Callback::DebugPolling(callback) => {
                let mut native_context = NativeF64ExecutionContext::new(
                    context,
                    native_frame,
                    entry.descriptor.work_units,
                    function_identity,
                    context.debugger_attached(),
                    entry.descriptor.entry_safepoint_id,
                    entry.descriptor.safepoint_ids.clone(),
                );
                callback(&mut native_context, &numeric_arguments)
            }
        }));
        let poll = match invocation {
            Ok(result) => result,
            Err(_) => Err(HostError::Panicked),
        };
        let pop_result = context.pop_native_execution_frame(execution_frame);
        let leave_result = context.leave_native_frame(native_frame);
        pop_result.map_err(|_| HostError::CallbackFailed)?;
        leave_result.map_err(HostError::Runtime)?;
        poll.map(Some)
    }

    fn clone_for_reentrant_execution(&self) -> Option<Box<dyn Host>> {
        Some(Box::new(self.clone()))
    }

    fn module_for_callable(
        &self,
        heap: &Heap,
        callee: Value,
    ) -> Result<Option<Rc<ExecutableModule>>, InterpreterError> {
        let owners = self.module_owners.borrow();
        for module in owners.iter().rev() {
            if module.contains_callable(heap, callee)? {
                return Ok(Some(Rc::clone(module)));
            }
        }
        Ok(None)
    }

    fn registered_function_may_reenter(&self, function: HostFunctionToken) -> bool {
        self.snapshot_token(function)
            .is_ok_and(|entry| entry.descriptor.effects & EFFECT_MAY_REENTER != 0)
    }

    fn registered_function_frame_info(
        &self,
        function: HostFunctionToken,
    ) -> Option<(String, String)> {
        let entry = self.snapshot_token(function).ok()?;
        Some((
            format!("host:{}", entry.descriptor.function_id),
            entry.descriptor.name,
        ))
    }

    fn capability_may_reenter(&self, capability: &str) -> bool {
        self.snapshot(capability)
            .is_ok_and(|entry| entry.descriptor.effects & EFFECT_MAY_REENTER != 0)
    }

    fn capability_name_by_identity(&self, identity: u64) -> Option<String> {
        self.ensure_owner_thread().ok()?;
        let state = self.inner.state.borrow();
        let index = *state.by_capability_identity.get(&identity)?;
        state
            .slots
            .get(index)?
            .registered
            .as_ref()
            .map(|entry| entry.descriptor.name.clone())
    }

    fn enqueue_promise_job(
        &mut self,
        heap: &mut Heap,
        reaction: PromiseReaction,
    ) -> Result<(), HostError> {
        self.queue_promise_reaction(heap, reaction)
    }

    fn call(
        &mut self,
        _heap: &mut Heap,
        _capability: &str,
        _arguments: &[Value],
    ) -> Result<Value, HostError> {
        Err(HostError::Denied)
    }

    fn call_with_context(
        &mut self,
        context: &mut HostCallContext<'_>,
        capability: &str,
        arguments: &[Value],
    ) -> Result<HostCallCompletion, HostError> {
        if context.heap_identity() != self.heap_identity {
            return Err(HostError::WrongRuntime);
        }
        if arguments.len() > MAX_HOST_ARGUMENTS {
            return throw_host_error(context, "RangeError: too many host arguments");
        }
        let _active = self.enter_dispatch().map_err(|_| HostError::Denied)?;
        let entry = self.snapshot(capability).map_err(|_| HostError::Denied)?;
        self.dispatch_entry(context, arguments, entry)
    }

    fn call_registered_with_context(
        &mut self,
        context: &mut HostCallContext<'_>,
        function: HostFunctionToken,
        arguments: &[Value],
    ) -> Result<HostCallCompletion, HostError> {
        if context.heap_identity() != self.heap_identity {
            return Err(HostError::WrongRuntime);
        }
        if arguments.len() > MAX_HOST_ARGUMENTS {
            return throw_host_error(context, "RangeError: too many host arguments");
        }
        let _active = self.enter_dispatch().map_err(|_| HostError::Denied)?;
        let entry = match self.snapshot_token(function) {
            Ok(entry) => entry,
            Err(HostRegistrationError::StaleSlot) => {
                return throw_host_error(context, "ReferenceError: stale or foreign host function");
            }
            Err(_) => return Err(HostError::Denied),
        };
        self.dispatch_entry(context, arguments, entry)
    }
}

fn stable_native_function_identity(function_id: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in function_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if hash == 0 { 1 } else { hash }
}

fn throw_host_error(
    context: &mut HostCallContext<'_>,
    message: &str,
) -> Result<HostCallCompletion, HostError> {
    let value = context.create_string(message).map_err(HostError::Runtime)?;
    Ok(HostCallCompletion::Throw(value))
}

fn invoke_c_handler(
    runtime: &Rc<OgmaRuntime>,
    context_handle: OgmaContextHandle,
    context: &mut HostCallContext<'_>,
    handler: CHostHandler,
    arguments: &[Value],
) -> Result<HostCallCompletion, HostError> {
    let runtime_ptr = Rc::as_ptr(runtime);

    if handler.signature == SIGNATURE_F64_BINARY
        && handler.signature_id == SIGNATURE_ID_F64_BINARY
        && handler.effects & COMPLEX_EFFECTS == 0
        && let (Some(thunk), [left, right]) = (handler.primitive_f64_thunk, arguments)
        && let (Some(left), Some(right)) = (left.as_number(), right.as_number())
    {
        let mut result = 0.0;
        let status = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: descriptor validation pins callback/user_data lifetime;
            // the ABI runtime and context handles are valid for this scope.
            unsafe {
                thunk(
                    runtime_ptr,
                    context_handle,
                    left,
                    right,
                    &mut result,
                    handler.user_data,
                )
            }
        }))
        .map_err(|_| HostError::Panicked)?;
        if status == OgmaStatus::OK {
            return Ok(HostCallCompletion::Normal(Value::number(result)));
        }
        if status != OgmaStatus::TYPE_MISMATCH {
            return callback_status_to_host_error(context, status);
        }
        // A type mismatch in the typed fast path deliberately falls back to
        // the required generic callback instead of leaking a transport status.
    }

    if handler.signature == SIGNATURE_NUMBER_HANDLE_BINARY
        && handler.signature_id == SIGNATURE_ID_NUMBER_HANDLE_BINARY
        && handler.effects & COMPLEX_EFFECTS == 0
        && let (Some(thunk), [left, right]) = (handler.number_handle_f64_thunk, arguments)
    {
        let left_handle = runtime.create_temp_handle(context, context_handle, *left)?;
        let right_handle = runtime.create_temp_handle(context, context_handle, *right)?;
        let mut result = 0.0;
        let status = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: descriptor validation pins callback/user_data lifetime;
            // handles are rooted until this callback scope exits.
            unsafe {
                thunk(
                    runtime_ptr,
                    context_handle,
                    left_handle,
                    right_handle,
                    &mut result,
                    handler.user_data,
                )
            }
        }))
        .map_err(|_| HostError::Panicked)?;
        if status == OgmaStatus::OK {
            return Ok(HostCallCompletion::Normal(Value::number(result)));
        }
        if status != OgmaStatus::TYPE_MISMATCH {
            return callback_status_to_host_error(context, status);
        }
        // Signature mismatch uses the generic callback as a checked fallback.
    }

    let mut handles = Vec::new();
    handles
        .try_reserve_exact(arguments.len())
        .map_err(|_| HostError::Runtime(HeapError::AllocationFailed))?;
    for argument in arguments {
        handles.push(runtime.create_temp_handle(context, context_handle, *argument)?);
    }
    let mut completion = OgmaCompletion::default();
    let status = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: descriptor validation pins callback/user_data lifetime;
        // the handles and completion remain alive for this synchronous call.
        unsafe {
            (handler.generic_callback)(
                runtime_ptr,
                context_handle,
                handles.as_ptr(),
                handles.len(),
                &mut completion,
                handler.user_data,
            )
        }
    }))
    .map_err(|_| HostError::Panicked)?;
    if status != OgmaStatus::OK {
        return callback_status_to_host_error(context, status);
    }
    if completion.kind == COMPLETION_INTERRUPTED {
        if handler.abi_minor < 8 || completion.value != OgmaHandle::default() {
            return Err(HostError::InvalidCompletion);
        }
        let interruption = match completion.reserved {
            EXECUTION_INTERRUPTION_FUEL_EXHAUSTED => ExecutionInterruption::FuelExhausted,
            EXECUTION_INTERRUPTION_CANCELLED => ExecutionInterruption::Cancelled,
            EXECUTION_INTERRUPTION_DEADLINE_EXCEEDED => ExecutionInterruption::DeadlineExceeded,
            _ => return Err(HostError::InvalidCompletion),
        };
        return Ok(HostCallCompletion::Interrupted(interruption));
    }
    if completion.reserved != 0 || !matches!(completion.kind, COMPLETION_NORMAL | COMPLETION_THROW)
    {
        return Err(HostError::InvalidCompletion);
    }
    let value = runtime.resolve_temp_handle(context, context_handle, completion.value)?;
    Ok(if completion.kind == COMPLETION_THROW {
        HostCallCompletion::Throw(value)
    } else {
        HostCallCompletion::Normal(value)
    })
}

fn callback_status_to_host_error(
    context: &mut HostCallContext<'_>,
    status: OgmaStatus,
) -> Result<HostCallCompletion, HostError> {
    match status {
        OgmaStatus::TYPE_MISMATCH => {
            throw_host_error(context, "TypeError: host callback argument mismatch")
        }
        OgmaStatus::OUT_OF_RANGE => {
            throw_host_error(context, "RangeError: host callback conversion failed")
        }
        OgmaStatus::STALE_HANDLE => {
            throw_host_error(context, "ReferenceError: stale or foreign host handle")
        }
        OgmaStatus::WRONG_THREAD | OgmaStatus::BUSY | OgmaStatus::REENTRANCY_LIMIT => {
            Err(HostError::CallbackFailed)
        }
        OgmaStatus::PANIC => Err(HostError::Panicked),
        OgmaStatus::INVALID_COMPLETION => Err(HostError::InvalidCompletion),
        _ => Err(HostError::CallbackFailed),
    }
}

/// Validated, loaded Rust execution facade for one Runtime.
impl Context<'_> {
    fn retained_host_function_registries(&self) -> Vec<HostFunctionRegistry> {
        let mut registry_ids = Vec::new();
        let mut registries = Vec::new();
        let mut include = |registry: &HostFunctionRegistry| {
            let id = registry.registry_id();
            if !registry_ids.contains(&id) {
                registry_ids.push(id);
                registries.push(registry.clone());
            }
        };

        include(&self.host_functions);
        for job in &self.runtime.jobs.queue {
            include(&job.host_functions);
        }
        for registry in self.runtime.async_tasks.borrow().host_function_registries() {
            include(registry);
        }
        if let Some(batch) = &self.runtime.jobs.active_promise_reaction_batch {
            include(&batch.host_functions);
        }
        registries
    }

    fn pending_promise_reactions_excluding(&self, excluded_registry_id: u64) -> usize {
        self.retained_host_function_registries()
            .iter()
            .filter(|registry| registry.registry_id() != excluded_registry_id)
            .map(HostFunctionRegistry::pending_promise_reaction_count)
            .sum()
    }

    fn pending_promise_reactions_across_registries(&self) -> usize {
        self.retained_host_function_registries()
            .iter()
            .map(HostFunctionRegistry::pending_promise_reaction_count)
            .sum()
    }

    fn refresh_promise_reaction_capacity(&self, registry: &HostFunctionRegistry) {
        self.refresh_promise_reaction_capacity_with_reserved_slots(registry, 0);
    }

    fn refresh_promise_reaction_capacity_with_reserved_slots(
        &self,
        registry: &HostFunctionRegistry,
        reserved_slots: usize,
    ) {
        let active_batch_slots =
            usize::from(self.runtime.jobs.active_promise_reaction_batch.is_some());
        let capacity = self
            .runtime
            .config
            .max_pending_jobs
            .saturating_sub(self.runtime.jobs.queue.len())
            .saturating_sub(self.pending_promise_reactions_excluding(registry.registry_id()))
            .saturating_sub(active_batch_slots)
            .saturating_sub(reserved_slots);
        registry.set_max_pending_jobs(capacity);
    }

    fn flush_pending_promise_reactions(&mut self) -> Result<usize, JobQueueError> {
        self.flush_pending_promise_reactions_with_reserved_slots(0)
    }

    fn flush_pending_promise_reactions_with_reserved_slots(
        &mut self,
        reserved_slots: usize,
    ) -> Result<usize, JobQueueError> {
        let registries = self.retained_host_function_registries();
        let mut enqueued = 0;
        for registry in registries {
            self.refresh_promise_reaction_capacity_with_reserved_slots(&registry, reserved_slots);
            enqueued += self.flush_pending_promise_reactions_for_with_reserved_slots(
                &registry,
                reserved_slots,
            )?;
        }
        Ok(enqueued)
    }

    /// Transfers reactions staged by this or an earlier Context into Runtime FIFO.
    ///
    /// The registry retains its executable-module owners, so callbacks created
    /// by a job remain resolvable after the Context that originally loaded them
    /// has been dropped.
    pub(crate) fn promise_reaction_to_pending_job(
        &mut self,
        registry: &HostFunctionRegistry,
        reaction: QueuedPromiseReaction,
    ) -> Result<PendingJob, JobQueueError> {
        let callback_root = reaction.callback;
        let module_result = if let Some(callback_root) = callback_root {
            self.runtime
                .heap
                .resolve_host_handle(callback_root)
                .map_err(JobQueueError::Heap)
                .and_then(|callback| {
                    let owners = registry.module_owners.borrow();
                    let is_host_function = self
                        .runtime
                        .heap
                        .host_function_token(callback)
                        .map_err(JobQueueError::Heap)?
                        .is_some();
                    if is_host_function {
                        Ok(owners.last().cloned())
                    } else {
                        for candidate in owners.iter().rev() {
                            if candidate
                                .contains_callable(&self.runtime.heap, callback)
                                .map_err(JobQueueError::Interpreter)?
                            {
                                return Ok(Some(Rc::clone(candidate)));
                            }
                        }
                        Ok(None)
                    }
                })
        } else {
            Ok(None)
        };
        let module = match module_result {
            Ok(Some(module)) => Some(module),
            Ok(None) if callback_root.is_none() => None,
            Ok(None) => {
                let _ = release_queued_promise_reaction(&mut self.runtime.heap, reaction);
                return Err(JobQueueError::InvalidCallback);
            }
            Err(error) => {
                let _ = release_queued_promise_reaction(&mut self.runtime.heap, reaction);
                return Err(error);
            }
        };
        let mut arguments = Vec::new();
        if arguments.try_reserve_exact(1).is_err() {
            let _ = release_queued_promise_reaction(&mut self.runtime.heap, reaction);
            return Err(JobQueueError::AllocationFailed);
        }
        let QueuedPromiseReaction {
            callback,
            argument,
            child,
            rejected,
            accounting,
        } = reaction;
        arguments.push(argument);
        Ok(PendingJob {
            module,
            callback,
            arguments,
            promise_child: Some(child),
            promise_rejected: rejected,
            async_task_id: None,
            async_promise: None,
            async_completion: None,
            promise_reaction_batch: None,
            host_functions: registry.clone(),
            accounting,
        })
    }

    fn flush_pending_promise_reactions_for(
        &mut self,
        registry: &HostFunctionRegistry,
    ) -> Result<usize, JobQueueError> {
        self.flush_pending_promise_reactions_for_with_reserved_slots(registry, 0)
    }

    fn flush_pending_promise_reactions_for_with_reserved_slots(
        &mut self,
        registry: &HostFunctionRegistry,
        reserved_slots: usize,
    ) -> Result<usize, JobQueueError> {
        let active_batch_slots =
            usize::from(self.runtime.jobs.active_promise_reaction_batch.is_some());
        let capacity = self
            .runtime
            .config
            .max_pending_jobs
            .saturating_sub(self.pending_promise_reactions_excluding(registry.registry_id()))
            .saturating_sub(active_batch_slots)
            .saturating_sub(reserved_slots);
        let mut pending = registry.pending_promise_reactions.borrow_mut();
        let mut enqueued = 0;

        while !pending.is_empty() {
            if self.runtime.jobs.state == JobQueueState::Shutdown {
                let mut first_error = None;
                while let Some(reaction) = pending.pop_front() {
                    if let Err(error) =
                        release_queued_promise_reaction(&mut self.runtime.heap, reaction)
                    {
                        first_error.get_or_insert(error);
                    }
                }
                return match first_error {
                    Some(error) => Err(JobQueueError::Heap(error)),
                    None => Err(JobQueueError::ShuttingDown),
                };
            }

            if self.runtime.jobs.queue.len() >= capacity {
                break;
            }
            self.runtime
                .jobs
                .queue
                .try_reserve(1)
                .map_err(|_| JobQueueError::AllocationFailed)?;

            let reaction = pending.front().expect("non-empty reaction queue");
            let module = if let Some(callback_root) = reaction.callback {
                let callback = match self.runtime.heap.resolve_host_handle(callback_root) {
                    Ok(callback) => callback,
                    Err(error) => {
                        let reaction = pending.pop_front().expect("front reaction exists");
                        let _ = release_queued_promise_reaction(&mut self.runtime.heap, reaction);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                let owners = registry.module_owners.borrow();
                let mut owner = None;
                if self
                    .runtime
                    .heap
                    .host_function_token(callback)
                    .map_err(JobQueueError::Heap)?
                    .is_some()
                {
                    // Host function callbacks use the verified module only as
                    // an execution dispatcher; their token is resolved by the
                    // owning registry inside execute_callable().
                    owner = owners.last().cloned();
                } else {
                    for candidate in owners.iter().rev() {
                        match candidate.contains_callable(&self.runtime.heap, callback) {
                            Ok(true) => {
                                owner = Some(Rc::clone(candidate));
                                break;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                drop(owners);
                                let reaction = pending.pop_front().expect("front reaction exists");
                                let _ = release_queued_promise_reaction(
                                    &mut self.runtime.heap,
                                    reaction,
                                );
                                return Err(JobQueueError::Interpreter(error));
                            }
                        }
                    }
                }
                drop(owners);
                match owner {
                    Some(module) => Some(module),
                    None => {
                        let reaction = pending.pop_front().expect("front reaction exists");
                        let _ = release_queued_promise_reaction(&mut self.runtime.heap, reaction);
                        return Err(JobQueueError::InvalidCallback);
                    }
                }
            } else {
                None
            };

            let mut arguments = Vec::new();
            arguments
                .try_reserve_exact(1)
                .map_err(|_| JobQueueError::AllocationFailed)?;
            arguments.push(reaction.argument);

            // All fallible preparation is complete. Only now transfer roots
            // and external-memory accounting into the Runtime dispatch queue.
            let reaction = pending.pop_front().expect("front reaction exists");
            self.runtime.jobs.queue.push_back(PendingJob {
                module,
                callback: reaction.callback,
                arguments,
                promise_child: Some(reaction.child),
                promise_rejected: reaction.rejected,
                async_task_id: None,
                async_promise: None,
                async_completion: None,
                promise_reaction_batch: None,
                host_functions: registry.clone(),
                accounting: reaction.accounting,
            });
            enqueued += 1;
        }

        Ok(enqueued)
    }
}

pub(crate) fn release_queued_promise_reaction(
    heap: &mut Heap,
    reaction: QueuedPromiseReaction,
) -> Result<(), HeapError> {
    let mut first_error = None;
    if let Some(callback) = reaction.callback
        && let Err(error) = heap.release_host_handle(callback)
    {
        first_error.get_or_insert(error);
    }
    for root in [reaction.argument, reaction.child] {
        if let Err(error) = heap.release_host_handle(root) {
            first_error.get_or_insert(error);
        }
    }
    if let Err(error) = heap.release_external_memory(reaction.accounting) {
        first_error.get_or_insert(error);
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogma_compiler::compile_to_bytecode;
    use ogma_core_ir::FunctionDocument;
    use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
    use oxc_allocator::Allocator;
    use serde_json::from_str;

    fn compile_source(source_text: &str) -> Vec<Vec<u8>> {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "embedding-test",
            "memory:///embedding-test.js",
            None,
            source_text,
        )
        .expect("valid source");
        let parsed =
            parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
        compile_to_bytecode(&parsed)
            .expect("source compiles to M1 OGMB")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect()
    }

    #[test]
    fn ogm66_native_transition_consumer_fixture_compiles_and_loads_without_tdz_errors() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let module = context
            .load_module_with_id(compile_source(include_str!(
                "../../../benchmarks/backend-codegen/sources/ogm66-native-transition-consumer.js"
            )))
            .expect("the exact native transition/construct consumer fixture verifies");
        let functions = context
            .functions_in_module(module)
            .expect("enumerate verified transition functions");
        for expected in [
            "runOgm66NativeConstruct",
            "runOgm66NativeConstructPrimitive",
            "runOgm66NativeConstructObject",
            "runOgm66NativeConstructThrow",
            "runOgm66NativeConstructNonConstructor",
        ] {
            assert!(
                functions.iter().any(|function| function.name == expected),
                "verified transition fixture must retain {expected}"
            );
        }
    }

    #[test]
    fn ordinary_javascript_constructor_has_assignable_default_prototype_and_inherited_method() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let module = context
            .load_module_with_id(compile_source(
                r#"
                    function run() {
                        function Target(value) {
                            this.value = value;
                        }
                        Target.prototype.bump = function() {
                            return this.value + 1;
                        };
                        return (new Target(73)).bump();
                    }
                "#,
            ))
            .expect("ordinary function declaration and prototype assignment compile");
        let entry = context
            .functions_in_module(module)
            .expect("enumerate module functions")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run entry")
            .id;
        let report = context
            .execute_in_module(module, &entry, &[], ExecutionRequest::default())
            .expect("new Target(73).bump() executes");
        match report.completion {
            ExecutionCompletion::Return(value) => assert_eq!(value.as_number(), Some(74.0)),
            completion => panic!("expected constructor result 74, got {completion:?}"),
        }
    }

    fn compile_esm_failure(module_id: &str, source_text: &str) -> ogma_compiler::CompileFailure {
        let allocator = Allocator::default();
        let source = SourceFile::new(module_id, "memory:///module.mjs", None, source_text)
            .expect("valid module source");
        let parsed = parse(
            &allocator,
            &source,
            ParseRequestOptions {
                goal: ogma_frontend::ParseGoal::Module,
                mode: ogma_frontend::ParseMode::Sloppy,
            },
        )
        .expect("module parses");
        compile_to_bytecode(&parsed).expect_err("mutable Promise aliases are outside the M1 subset")
    }

    fn host_call_artifacts() -> Vec<Vec<u8>> {
        let document: FunctionDocument = from_str(include_str!(
            "../../../tests/core-ir/fixtures/positive-host-call.json"
        ))
        .expect("canonical host-call fixture");
        ogma_compiler::bytecode::compile_functions(&[document])
            .expect("Core IR fixture compiles to OGMB")
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect()
    }

    fn compile_esm(module_id: &str, source_text: &str) -> ResolvedModule {
        let allocator = Allocator::default();
        let source = SourceFile::new(module_id, "memory:///module.mjs", None, source_text)
            .expect("valid module source");
        let parsed = parse(
            &allocator,
            &source,
            ParseRequestOptions {
                goal: ogma_frontend::ParseGoal::Module,
                mode: ogma_frontend::ParseMode::Sloppy,
            },
        )
        .expect("module parses");
        let compiled = compile_to_bytecode(&parsed).expect("module compiles");
        ResolvedModule {
            descriptor: compiled.module.expect("Module goal descriptor"),
            artifacts: compiled
                .functions
                .into_iter()
                .map(|function| function.artifact.bytes)
                .collect(),
        }
    }

    struct MemoryModuleResolver {
        modules: HashMap<String, ResolvedModule>,
        requests: HashMap<(String, String), String>,
    }

    struct OrderedModuleResolver {
        modules: HashMap<String, ResolvedModule>,
        requests: HashMap<(String, String), String>,
        resolved_specifiers: Vec<String>,
    }

    impl ModuleResolver for OrderedModuleResolver {
        fn resolve(
            &mut self,
            referrer_module_id: &str,
            specifier: &str,
        ) -> Result<String, ModuleResolverError> {
            self.resolved_specifiers.push(specifier.to_owned());
            self.requests
                .get(&(referrer_module_id.to_owned(), specifier.to_owned()))
                .cloned()
                .ok_or_else(|| {
                    ModuleResolverError::new(format!(
                        "unmapped module request {referrer_module_id:?} -> {specifier:?}"
                    ))
                })
        }

        fn load(&mut self, module_id: &str) -> Result<ResolvedModule, ModuleResolverError> {
            self.modules
                .get(module_id)
                .cloned()
                .ok_or_else(|| ModuleResolverError::new(format!("unknown module {module_id:?}")))
        }
    }

    impl ModuleResolver for MemoryModuleResolver {
        fn resolve(
            &mut self,
            referrer_module_id: &str,
            specifier: &str,
        ) -> Result<String, ModuleResolverError> {
            self.requests
                .get(&(referrer_module_id.to_owned(), specifier.to_owned()))
                .cloned()
                .ok_or_else(|| {
                    ModuleResolverError::new(format!(
                        "unmapped module request {referrer_module_id:?} -> {specifier:?}"
                    ))
                })
        }

        fn load(&mut self, module_id: &str) -> Result<ResolvedModule, ModuleResolverError> {
            self.modules
                .get(module_id)
                .cloned()
                .ok_or_else(|| ModuleResolverError::new(format!("unknown module {module_id:?}")))
        }
    }

    #[test]
    fn esm_ambiguous_star_export_releases_temporary_module_roots() {
        let entry = compile_esm(
            "entry",
            "import { value } from 'barrel'; export const observed = value;",
        );
        let barrel = compile_esm("barrel", "export * from 'left'; export * from 'right';");
        let left = compile_esm("left", "export const value = 1;");
        let right = compile_esm("right", "export const value = 2;");
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("barrel".to_owned(), barrel),
                ("left".to_owned(), left),
                ("right".to_owned(), right),
            ]),
            requests: HashMap::from([
                (
                    ("entry".to_owned(), "barrel".to_owned()),
                    "barrel".to_owned(),
                ),
                (("barrel".to_owned(), "left".to_owned()), "left".to_owned()),
                (
                    ("barrel".to_owned(), "right".to_owned()),
                    "right".to_owned(),
                ),
            ]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .collect()
            .expect("normalize Context initialization allocations before measuring the baseline");
        let initial_live_objects = context.heap_stats().live_objects;

        let error = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect_err("conflicting star exports must fail during linking");
        assert!(matches!(
            error,
            ModuleGraphError::AmbiguousExport { module_id, export_name }
                if module_id == "barrel" && export_name == "value"
        ));

        context.collect().expect("collect failed graph instances");
        assert_eq!(
            context.heap_stats().live_objects,
            initial_live_objects,
            "all temporary module entry closures must be released on link failure"
        );
        assert_eq!(
            context.heap_stats().external_memory_bytes,
            0,
            "failed linking must not leak persistent root accounting"
        );
    }

    #[test]
    fn esm_thrown_dependency_is_reported_and_failure_is_cached() {
        let dependency = compile_esm("dependency", "export const value = 17; throw 23;");
        let entry = compile_esm(
            "entry",
            "import { value } from 'dependency'; export const observed = value;",
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("dependency".to_owned(), dependency),
            ]),
            requests: HashMap::from([(
                ("entry".to_owned(), "dependency".to_owned()),
                "dependency".to_owned(),
            )]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        let report = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("a thrown module completion is reported, not a linker error");
        assert_eq!(report.failure.as_deref(), Some("dependency"));
        assert_eq!(report.evaluations.len(), 1);
        let thrown = match report.evaluations[0].completion {
            ModuleEvaluationCompletion::Threw(value) => value,
            completion => panic!("expected thrown dependency completion, got {completion:?}"),
        };
        assert_eq!(
            context
                .resolve(thrown)
                .expect("persistent throw value")
                .as_number(),
            Some(23.0)
        );

        let cached = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("cached failure is deterministic");
        assert!(cached.reused_module_cache);
        assert!(cached.evaluations.is_empty());
        assert_eq!(cached.failure.as_deref(), Some("dependency"));
        context.release(thrown).expect("release thrown completion");
    }

    #[test]
    fn esm_default_named_and_star_reexports_resolve_to_live_bindings() {
        let dependency = compile_esm(
            "dependency",
            "export const named = 41; export const defaultValue = 9;",
        );
        let barrel = compile_esm(
            "barrel",
            "export { defaultValue as default } from 'dependency'; export { named as alias } from 'dependency'; export * from 'dependency';",
        );
        let entry = compile_esm(
            "entry",
            "import primary, { alias, named } from 'barrel'; export const total = primary + alias + named;",
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("barrel".to_owned(), barrel),
                ("dependency".to_owned(), dependency),
            ]),
            requests: HashMap::from([
                (
                    ("entry".to_owned(), "barrel".to_owned()),
                    "barrel".to_owned(),
                ),
                (
                    ("barrel".to_owned(), "dependency".to_owned()),
                    "dependency".to_owned(),
                ),
            ]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        let report = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("default and named re-exports link");
        assert_eq!(report.failure, None);
        assert_eq!(
            report
                .evaluations
                .iter()
                .map(|record| record.module_id.as_str())
                .collect::<Vec<_>>(),
            vec!["dependency", "barrel", "entry"]
        );
        let total = context
            .read_module_export("entry", "total")
            .expect("read total export");
        assert_eq!(
            context.resolve(total).expect("resolve total").as_number(),
            Some(91.0)
        );
        context.release(total).expect("release total root");
    }

    #[test]
    fn esm_graph_resolves_links_live_imports_evaluates_dependencies_and_caches() {
        let dependency = compile_esm("dependency", "export const value = 41;");
        let importer = compile_esm(
            "entry",
            "import { value } from 'dependency'; export const observed = value + 1;",
        );
        let imported_binding = importer.descriptor.imports[0]
            .local_binding
            .clone()
            .expect("named import local binding");
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("dependency".to_owned(), dependency),
                ("entry".to_owned(), importer),
            ]),
            requests: HashMap::from([(
                ("entry".to_owned(), "dependency".to_owned()),
                "dependency".to_owned(),
            )]),
        };

        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let report = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("ESM graph links and evaluates");
        assert_eq!(report.modules_instantiated.len(), 2);
        assert_eq!(
            report
                .evaluations
                .iter()
                .map(|record| record.module_id.as_str())
                .collect::<Vec<_>>(),
            vec!["dependency", "entry"]
        );
        assert_eq!(report.failure, None);
        let observed = context
            .read_module_export("entry", "observed")
            .expect("read exported module binding");
        assert_eq!(
            context
                .resolve(observed)
                .expect("persistent export")
                .as_number(),
            Some(42.0)
        );
        context.release(observed).expect("release export root");

        let imported = context
            .read_module_binding("entry", &imported_binding)
            .expect("read imported live binding");
        assert_eq!(
            context
                .resolve(imported)
                .expect("persistent import")
                .as_number(),
            Some(41.0)
        );
        context.release(imported).expect("release import root");

        let cached = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("cached graph evaluation");
        assert!(cached.reused_module_cache);
        assert!(cached.evaluations.is_empty());
        assert_eq!(cached.modules_instantiated.len(), 2);
    }

    #[test]
    fn esm_mutable_promise_aliases_fail_with_an_explicit_compiler_diagnostic() {
        let fixtures = [
            (
                "promise-finally",
                "Promise.resolve(0).finally(function() {});",
                "lowering.promise_finally_unsupported",
            ),
            (
                "queue-microtask",
                "queueMicrotask(function() {});",
                "lowering.node_scheduler_unsupported",
            ),
            (
                "node-next-tick",
                "process.nextTick(function() {});",
                "lowering.node_scheduler_unsupported",
            ),
            (
                "node-set-timeout",
                "setTimeout(function() {}, 0);",
                "lowering.node_scheduler_unsupported",
            ),
            (
                "promise-constructor",
                "new Promise(function(resolve) {});",
                "lowering.unresolved_global",
            ),
            (
                "mutable-let",
                "let pending = Promise.resolve(0); pending.then(function() {});",
                "lowering.mutable_promise_alias_unsupported",
            ),
            (
                "mutable-var",
                "var pending = Promise.resolve(0); pending.catch(function() {});",
                "lowering.mutable_promise_alias_unsupported",
            ),
            (
                "mutable-assignment",
                "let pending; pending = Promise.resolve(0); pending.then(function() {});",
                "lowering.mutable_promise_alias_unsupported",
            ),
            (
                "mutable-branch",
                "let pending = Promise.resolve(0); if (true) { pending = 1; } pending.then(function() {});",
                "lowering.mutable_promise_alias_unsupported",
            ),
        ];

        for (module_id, source, expected_code) in fixtures {
            let failure = compile_esm_failure(module_id, source);
            assert!(
                matches!(
                    &failure,
                    ogma_compiler::CompileFailure::Lowering(diagnostics)
                        if diagnostics.iter().any(|item| item.code == expected_code)
                ),
                "unsupported fixture {module_id:?} must fail with {expected_code:?}: {failure:?}"
            );
        }
    }

    #[test]
    fn promise_self_scheduling_yields_at_total_budget_and_cancels_bounded_work() {
        let entry = compile_esm(
            "entry",
            r#"
                export let count = 0;
                function spin() {
                    count = count + 1;
                    Promise.resolve().then(spin);
                }
                Promise.resolve().then(spin);
            "#,
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("entry".to_owned(), entry)]),
            requests: HashMap::new(),
        };
        let engine = Engine::new(EngineConfig {
            max_pending_jobs: 2,
            max_jobs_per_pump: 2,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("start self-scheduling Promise chain");
        let report = context
            .run_promise_jobs_until_idle(Some(5))
            .expect("run under a bounded total-work budget");
        assert_eq!(report.outcome, crate::JobPumpOutcome::BudgetExhausted);
        assert_eq!(report.jobs_executed, 5);
        assert_eq!(context.pending_promise_jobs(), 1);

        let count = context
            .read_module_export("entry", "count")
            .expect("read bounded callback count");
        assert_eq!(
            context
                .resolve(count)
                .expect("resolve callback count")
                .as_number(),
            Some(5.0)
        );
        context.release(count).expect("release count root");

        assert_eq!(
            context
                .cancel_pending_promise_jobs()
                .expect("cancel remaining self-scheduled job"),
            1
        );
        assert_eq!(context.pending_promise_jobs(), 0);
        context.collect().expect("collect cancelled Promise chain");
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn esm_promise_jobs_preserve_fifo_order_and_nested_reactions() {
        let entry = compile_esm(
            "entry",
            r#"
                export let order = "";
                const resolved = Promise.resolve(0);
                resolved.then(function() {
                    order = order + "1";
                    Promise.resolve(0).then(function() {
                        order = order + "3";
                    });
                });
                Promise.resolve(0).then(function() {
                    order = order + "2";
                });
            "#,
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("entry".to_owned(), entry)]),
            requests: HashMap::new(),
        };
        let engine = Engine::new(EngineConfig {
            max_jobs_per_pump: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("evaluate ESM with Promise jobs");
        assert_eq!(context.pending_promise_jobs(), 2);

        let first_turn = context
            .pump_promise_jobs(None)
            .expect("run first bounded PromiseJobs turn");
        assert_eq!(first_turn.outcome, crate::JobPumpOutcome::BudgetExhausted);
        assert_eq!(first_turn.jobs_executed, 1);
        assert_eq!(
            context.pending_promise_jobs(),
            2,
            "the nested reaction must be appended after the already queued second reaction"
        );

        let drained = context
            .run_promise_jobs_until_idle(Some(2))
            .expect("drain remaining FIFO reactions");
        assert_eq!(drained.outcome, crate::JobPumpOutcome::Progress);
        assert_eq!(drained.jobs_executed, 2);
        assert_eq!(context.pending_promise_jobs(), 0);

        let order = context
            .read_module_export("entry", "order")
            .expect("read Promise callback side effects");
        let value = context.resolve(order).expect("resolve exported order");
        let units = context
            .read_string_utf16(value)
            .expect("Promise order is a string");
        assert_eq!(String::from_utf16(&units).expect("valid UTF-16"), "123");
        context.release(order).expect("release order root");
    }

    #[test]
    fn promise_reactions_from_previous_context_are_pumped_by_the_runtime() {
        let entry = compile_esm(
            "entry",
            r#"
                Promise.resolve().then(function() {
                    Promise.resolve().then(function() {});
                });
            "#,
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("entry".to_owned(), entry)]),
            requests: HashMap::new(),
        };
        let engine = Engine::new(EngineConfig {
            max_jobs_per_pump: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");

        {
            let mut context = runtime.create_context().expect("first Context");
            context
                .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
                .expect("evaluate module and stage its Promise reaction");
            assert_eq!(context.pending_promise_jobs(), 1);
        }

        let mut context = runtime
            .create_context()
            .expect("create a new Context on the same Runtime");
        assert_eq!(context.pending_promise_jobs(), 1);

        let first_turn = context
            .pump_promise_jobs(None)
            .expect("dispatch callback retained by previous Context");
        assert_eq!(first_turn.jobs_executed, 1);
        assert_eq!(
            context.pending_promise_jobs(),
            1,
            "the nested reaction must be transferred from the previous registry"
        );

        let second_turn = context
            .pump_promise_jobs(None)
            .expect("dispatch nested reaction");
        assert_eq!(second_turn.jobs_executed, 1);
        assert_eq!(context.pending_promise_jobs(), 0);
        context
            .collect()
            .expect("collect unreachable settled Promise objects");
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn esm_promise_jobs_match_the_pinned_node_shared_source_fixture() {
        let entry = compile_esm(
            "entry",
            include_str!("../../../tests/node-scheduling/fixtures/promise-jobs-module.mjs"),
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("entry".to_owned(), entry)]),
            requests: HashMap::new(),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("evaluate the source shared with the pinned Node reference runner");
        let drained = context
            .run_promise_jobs_until_idle(None)
            .expect("drain PromiseJobs and nested Promise adoption");
        assert_eq!(drained.outcome, crate::JobPumpOutcome::Progress);
        assert_eq!(context.pending_promise_jobs(), 0);

        let trace = context
            .read_module_export("entry", "trace")
            .expect("read shared-fixture event trace");
        let value = context.resolve(trace).expect("resolve shared trace");
        let units = context
            .read_string_utf16(value)
            .expect("shared trace is a string");
        assert_eq!(
            String::from_utf16(&units).expect("valid UTF-16"),
            "first,second,nested,"
        );
        context.release(trace).expect("release shared trace root");
        context.collect().expect("collect settled Promise graph");
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn esm_host_resolver_is_called_in_module_request_source_order() {
        let entry = compile_esm(
            "entry",
            "import 'first'; import 'second'; export const completed = true;",
        );
        let first = compile_esm("first", "export const first = 1;");
        let second = compile_esm("second", "export const second = 2;");
        let mut resolver = OrderedModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("first".to_owned(), first),
                ("second".to_owned(), second),
            ]),
            requests: HashMap::from([
                (("entry".to_owned(), "first".to_owned()), "first".to_owned()),
                (
                    ("entry".to_owned(), "second".to_owned()),
                    "second".to_owned(),
                ),
            ]),
            resolved_specifiers: Vec::new(),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("evaluate ordered static ModuleRequests");
        assert_eq!(resolver.resolved_specifiers, vec!["first", "second"]);
    }

    #[test]
    fn esm_module_requests_preserve_source_order_across_imports_and_reexports() {
        let first = compile_esm("first", "export const value = 1;");
        let second = compile_esm("second", "export const value = 2;");
        let entry = compile_esm(
            "entry",
            "export { value as first } from 'first'; import { value as second } from 'second'; export const observed = second;",
        );
        assert_eq!(entry.descriptor.requests, vec!["first", "second"]);

        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("first".to_owned(), first),
                ("second".to_owned(), second),
            ]),
            requests: HashMap::from([
                (("entry".to_owned(), "first".to_owned()), "first".to_owned()),
                (
                    ("entry".to_owned(), "second".to_owned()),
                    "second".to_owned(),
                ),
            ]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let report = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("resolve and evaluate ordered module requests");
        assert_eq!(
            report
                .evaluations
                .iter()
                .map(|record| record.module_id.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second", "entry"]
        );
    }

    #[test]
    fn esm_link_failure_rolls_back_loaded_module_and_host_owner() {
        let entry = compile_esm(
            "entry",
            "import { value } from 'dependency'; export const observed = value;",
        );
        let invalid_dependency = compile_esm("dependency", "export const other = 1;");
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([
                ("entry".to_owned(), entry),
                ("dependency".to_owned(), invalid_dependency),
            ]),
            requests: HashMap::from([(
                ("entry".to_owned(), "dependency".to_owned()),
                "dependency".to_owned(),
            )]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        assert!(matches!(
            context.evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default()),
            Err(ModuleGraphError::MissingExport { .. })
        ));
        assert_eq!(context.loaded_module_count(), 0);
        assert_eq!(context.host_functions.module_owners.borrow().len(), 0);
        assert!(context.module.is_none());

        resolver.modules.insert(
            "dependency".to_owned(),
            compile_esm("dependency", "export const value = 7;"),
        );
        let retry = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("a corrected graph can be loaded after a failed link");
        assert_eq!(retry.failure, None);
        assert_eq!(context.loaded_module_count(), 1);
        assert_eq!(context.host_functions.module_owners.borrow().len(), 1);
    }

    #[test]
    fn esm_runtime_error_is_cached_instead_of_leaving_module_evaluating() {
        let entry = compile_esm(
            "entry",
            "Promise.resolve().then(function() {}); Promise.resolve().then(function() {});",
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("entry".to_owned(), entry)]),
            requests: HashMap::new(),
        };
        let engine = Engine::new(EngineConfig {
            max_pending_jobs: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        assert!(
            context
                .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
                .is_err(),
            "the second Promise reaction exceeds the configured queue capacity"
        );
        let state = context
            .module_graph
            .as_ref()
            .and_then(|graph| graph.modules.get("entry"))
            .map(|module| module.state);
        assert_eq!(state, Some(ModuleEvaluationState::Failed));
        assert_eq!(context.pending_promise_jobs(), 1);
        context
            .cancel_pending_promise_jobs()
            .expect("release queued Promise reaction roots");

        let cached = context
            .evaluate_module_graph("entry", &mut resolver, ExecutionRequest::default())
            .expect("cached evaluation failure is reported without re-entering the Program");
        assert_eq!(cached.failure.as_deref(), Some("entry"));
        assert!(cached.evaluations.is_empty());
    }

    #[test]
    fn esm_graph_instantiates_entire_cycle_before_evaluating_either_module() {
        let first = compile_esm(
            "first",
            "import { second } from 'second'; export function readSecond() { return second; } export const first = 1;",
        );
        let second = compile_esm(
            "second",
            "import { first } from 'first'; export function readFirst() { return first; } export const second = 2;",
        );
        let mut resolver = MemoryModuleResolver {
            modules: HashMap::from([("first".to_owned(), first), ("second".to_owned(), second)]),
            requests: HashMap::from([
                (
                    ("first".to_owned(), "second".to_owned()),
                    "second".to_owned(),
                ),
                (
                    ("second".to_owned(), "first".to_owned()),
                    "first".to_owned(),
                ),
            ]),
        };
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let report = context
            .evaluate_module_graph("first", &mut resolver, ExecutionRequest::default())
            .expect("cyclic ESM graph links before any Program executes");
        assert_eq!(report.failure, None);
        assert_eq!(report.modules_instantiated.len(), 2);
        assert_eq!(report.evaluations.len(), 2);
        assert!(
            report
                .evaluations
                .iter()
                .any(|item| item.module_id == "first")
        );
        assert!(
            report
                .evaluations
                .iter()
                .any(|item| item.module_id == "second")
        );
        let first_export = context
            .read_module_export("first", "first")
            .expect("first cyclic export");
        let second_export = context
            .read_module_export("second", "second")
            .expect("second cyclic export");
        assert_eq!(
            context
                .resolve(first_export)
                .expect("first value")
                .as_number(),
            Some(1.0)
        );
        assert_eq!(
            context
                .resolve(second_export)
                .expect("second value")
                .as_number(),
            Some(2.0)
        );
        context.release(first_export).expect("release first");
        context.release(second_export).expect("release second");
    }

    #[test]
    fn abi_v1_layout_and_negotiation_are_fixed_and_feature_checked() {
        assert_eq!(std::mem::size_of::<OgmaAbiVersion>(), 24);
        assert_eq!(OgmaAbiVersion::current().struct_size, 24);
        assert_eq!(
            negotiate_abi(1, 0, FEATURE_OPAQUE_HANDLES | FEATURE_CALLBACKS),
            Ok(OgmaAbiVersion::current())
        );
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_NATIVE_ROOT_FRAMES,
            0
        );
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_EXECUTION_CALLS,
            0
        );
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_NATIVE_EXECUTION_POLLS,
            0
        );
        assert_eq!(OgmaAbiVersion::current().minor, 8);
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_EXECUTION_CONSTRUCTS,
            0,
            "ABI 1.7 must advertise reentrant constructor calls"
        );
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_HOST_CAPABILITY_CALLS,
            0,
            "ABI 1.8 must advertise native host-capability calls"
        );
        assert_eq!(
            negotiate_abi(1, 8, FEATURE_HOST_CAPABILITY_CALLS),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(1, 7, FEATURE_EXECUTION_CONSTRUCTS),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(1, 6, 0),
            Ok(OgmaAbiVersion::current()),
            "ABI 1.6 callers that do not require the 1.7 constructor capability remain compatible"
        );
        assert_ne!(
            OgmaAbiVersion::current().features & FEATURE_PROPERTY_READS,
            0,
            "ABI 1.5 must advertise callback-scoped named-property reads"
        );
        assert_eq!(
            negotiate_abi(1, 6, FEATURE_PROPERTY_WRITES),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(1, 5, FEATURE_PROPERTY_READS | FEATURE_PROPERTY_WRITES),
            Ok(OgmaAbiVersion::current()),
            "ABI 1.5 callers may opt into capabilities advertised by ABI 1.6"
        );
        assert_eq!(
            negotiate_abi(1, 5, FEATURE_PROPERTY_READS),
            Ok(OgmaAbiVersion::current()),
            "ABI 1.5 property reads remain compatible"
        );
        assert_eq!(
            negotiate_abi(1, 4, FEATURE_PROPERTY_READS),
            Ok(OgmaAbiVersion::current()),
            "minor-1.4 consumers may opt into a feature advertised by ABI 1.5"
        );
        assert_eq!(
            negotiate_abi(1, 4, 0),
            Ok(OgmaAbiVersion::current()),
            "ABI 1.4 consumers that do not require the new feature remain compatible"
        );
        let debugger_poll_enabled = cfg!(any(debug_assertions, feature = "debugger"));
        assert_eq!(
            OgmaAbiVersion::current().features & FEATURE_NATIVE_DEBUGGER_POLLS != 0,
            debugger_poll_enabled,
            "native debugger-poll negotiation must match the build profile"
        );
        assert_eq!(
            negotiate_abi(1, 0, FEATURE_NATIVE_ROOT_FRAMES | FEATURE_EXECUTION_CALLS),
            Ok(OgmaAbiVersion::current())
        );
        // Older minor consumers remain compatible when they do not require
        // optional capabilities added by later minor versions.
        assert_eq!(
            negotiate_abi(1, 1, FEATURE_NATIVE_ROOT_FRAMES),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(1, 1, FEATURE_EXECUTION_CALLS),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(2, 0, 0),
            Err(AbiNegotiationError::IncompatibleVersion)
        );
        assert_eq!(
            negotiate_abi(1, 2, FEATURE_EXECUTION_CALLS),
            Ok(OgmaAbiVersion::current())
        );
        assert_eq!(
            negotiate_abi(1, 3, FEATURE_NATIVE_EXECUTION_POLLS),
            Ok(OgmaAbiVersion::current())
        );
        let debugger_poll_negotiation = negotiate_abi(1, 4, FEATURE_NATIVE_DEBUGGER_POLLS);
        if debugger_poll_enabled {
            assert_eq!(debugger_poll_negotiation, Ok(OgmaAbiVersion::current()));
        } else {
            assert_eq!(
                debugger_poll_negotiation,
                Err(AbiNegotiationError::UnsupportedFeatures {
                    missing: FEATURE_NATIVE_DEBUGGER_POLLS
                })
            );
            // The symbol remains available for a stable C header, but a default
            // Release build must reject it before dereferencing any arguments.
            let status = unsafe {
                ogma_native_frame_debug_poll(
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(status, OgmaStatus::UNSUPPORTED_FEATURE);
        }
        assert_eq!(
            negotiate_abi(1, 0, 1 << 63),
            Err(AbiNegotiationError::UnsupportedFeatures { missing: 1 << 63 })
        );
    }

    #[test]
    fn owned_context_keeps_runtime_and_global_state_alive_across_executions() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut context = engine.create_owned_context().expect("owned Context");
        let runtime_id = context.runtime_id();
        context
            .load_module(compile_source(
                "function initialize() { globalThis.counter = 0; } function update() { globalThis.counter += 1; return globalThis.counter; }",
            ))
            .expect("game lifecycle fixture compiles and loads");
        let functions = context.functions().expect("function metadata");
        let initialize = functions
            .iter()
            .find(|function| function.name == "initialize")
            .expect("initialize hook")
            .id
            .clone();
        let update = functions
            .iter()
            .find(|function| function.name == "update")
            .expect("update hook")
            .id
            .clone();

        context
            .execute_persistent(&initialize, &[], ExecutionRequest::default())
            .expect("initialize hook");
        for expected in [1.0, 2.0] {
            let report = context
                .execute_persistent(&update, &[], ExecutionRequest::default())
                .expect("update hook");
            let PersistentCompletion::Return(value) = report.completion else {
                panic!("expected persistent numeric frame result");
            };
            assert_eq!(
                context
                    .resolve(value)
                    .expect("persistent frame value")
                    .as_number(),
                Some(expected)
            );
            context.release(value).expect("release frame value");
        }

        assert_eq!(context.runtime_id(), runtime_id);
        let global = context.global_this().expect("persistent globalThis");
        let counter = context
            .get_property(global, "counter")
            .expect("global counter property");
        assert_eq!(counter.as_number(), Some(2.0));
    }

    #[test]
    fn runtime_context_executes_compiler_produced_ogmb_and_persists_results() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine config");
        let mut runtime = engine.create_runtime().expect("independent Runtime");
        let mut context = runtime.create_context().expect("Context lifecycle");
        context
            .load_module(compile_source("function add(a, b) { return a + b; }"))
            .expect("verified module");
        let add_id = context
            .functions()
            .expect("verified function metadata")
            .into_iter()
            .find(|function| function.name == "add")
            .expect("compiled add function")
            .id;
        let report = context
            .execute_persistent(
                &add_id,
                &[Value::number(19.0), Value::number(23.0)],
                ExecutionRequest::default(),
            )
            .expect("compiled JavaScript executes");
        assert!(
            report.last_location.is_some(),
            "ExecutionRequest defaults to preserving report source locations"
        );
        let PersistentCompletion::Return(result) = report.completion else {
            panic!("expected persistent Return completion");
        };
        assert_eq!(
            context.resolve(result).expect("live root").as_number(),
            Some(42.0)
        );

        let report_without_location = context
            .execute_persistent(
                &add_id,
                &[Value::number(19.0), Value::number(23.0)],
                ExecutionRequest {
                    capture_last_location: false,
                    ..ExecutionRequest::default()
                },
            )
            .expect("embedding request disables only report location materialization");
        assert!(report_without_location.last_location.is_none());
        let PersistentCompletion::Return(without_location_result) =
            report_without_location.completion
        else {
            panic!("expected persistent Return without report source location");
        };
        assert_eq!(
            context
                .resolve(without_location_result)
                .expect("second live root")
                .as_number(),
            Some(42.0)
        );
        context
            .release(without_location_result)
            .expect("release second root");
        context.collect().expect("forced mark-sweep collection");
        assert_eq!(
            context
                .resolve(result)
                .expect("persistent root survives GC")
                .as_number(),
            Some(42.0)
        );
        context.release(result).expect("release root");
        assert!(context.resolve(result).is_err());
    }

    #[test]
    fn loaded_modules_have_stable_ids_and_can_execute_on_the_same_runtime() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        let first_id = context
            .load_module_with_id(compile_source("function answer() { return 7; }"))
            .expect("first module");
        let second_id = context
            .load_module_with_id(compile_source("function answer() { return 9; }"))
            .expect("second module");
        let first_functions = context
            .functions_in_module(first_id)
            .expect("first module functions remain addressable");
        let first_function = first_functions
            .iter()
            .find(|function| function.name == "answer")
            .expect("first answer function");
        let second_function = context
            .functions()
            .expect("active module functions")
            .into_iter()
            .find(|function| function.name == "answer")
            .expect("second answer function");

        assert_eq!(
            context
                .function_count_in_module(first_id)
                .expect("first module function count"),
            2
        );
        assert_ne!(first_id, second_id);
        assert_eq!(first_id.get(), 1);
        assert_eq!(second_id.get(), 2);
        assert_eq!(context.latest_loaded_module_id(), Some(second_id));

        let active = context
            .execute(&second_function.id, &[], ExecutionRequest::default())
            .expect("active module execution");
        assert!(matches!(
            active.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(9.0)
        ));

        let earlier = context
            .execute_in_module(
                first_id,
                &first_function.id,
                &[],
                ExecutionRequest::default(),
            )
            .expect("execute earlier module in the same Runtime");
        assert!(matches!(
            earlier.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(7.0)
        ));

        let persistent = context
            .execute_persistent_in_module(
                first_id,
                &first_function.id,
                &[],
                ExecutionRequest::default(),
            )
            .expect("persistent execution in earlier module");
        let PersistentCompletion::Return(persistent_value) = persistent.completion else {
            panic!("expected a persistent return value");
        };
        assert_eq!(
            context
                .resolve(persistent_value)
                .expect("persistent value")
                .as_number(),
            Some(7.0)
        );
        context
            .release(persistent_value)
            .expect("release persistent value");

        let missing_id = LoadedModuleId {
            runtime_id: first_id.runtime_id(),
            context_id: first_id.context_id(),
            sequence: 99,
        };
        assert!(matches!(
            context.execute_in_module(
                missing_id,
                &first_function.id,
                &[],
                ExecutionRequest::default()
            ),
            Err(ContextError::LoadedModuleNotFound(id)) if id == missing_id
        ));
        assert!(matches!(
            context.functions_in_module(missing_id),
            Err(ContextError::LoadedModuleNotFound(id)) if id == missing_id
        ));

        drop(context);
        let mut another_context = runtime.create_context().expect("second Context");
        let other_context_id = another_context
            .load_module_with_id(compile_source("function answer() { return 7; }"))
            .expect("same module in second Context");
        assert_eq!(other_context_id.get(), first_id.get());
        assert_ne!(other_context_id, first_id);
        assert!(matches!(
            another_context.execute_in_module(
                first_id,
                &first_function.id,
                &[],
                ExecutionRequest::default()
            ),
            Err(ContextError::LoadedModuleNotFound(id)) if id == first_id
        ));
    }

    #[test]
    fn registered_rust_host_function_dispatches_from_the_real_interpreter() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        context
            .register_host_function(
                HostFunctionDescriptor::new(1, "benchmark.host.echo"),
                |_call, arguments| {
                    let value = arguments[0].as_number().ok_or(HostError::Denied)?;
                    Ok(HostCallCompletion::Normal(Value::number(value + 11.0)))
                },
            )
            .expect("register host capability");
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("interpreter calls real Rust host service");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
    }

    #[test]
    fn host_panics_are_contained_and_converted_to_interpreter_errors() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        context
            .register_host_function(
                HostFunctionDescriptor::new(3, "benchmark.host.echo"),
                |_call, _arguments| -> Result<HostCallCompletion, HostError> {
                    panic!("host callback panic must be contained")
                },
            )
            .expect("register host function");
        let result = context.execute(
            "fn_host_call",
            &[Value::number(1.0)],
            ExecutionRequest::default(),
        );
        assert!(matches!(
            result,
            Err(ContextError::Interpreter(
                InterpreterError::HostCallbackPanicked
            ))
        ));
    }

    unsafe extern "C-unwind" fn c_get_i32(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: the dispatcher passes a readable array of arguments_len handles.
        let argument = unsafe { *arguments };
        let mut integer = 0_i32;
        // SAFETY: Runtime/context are borrowed for this callback invocation.
        let status = unsafe { ogma_context_get_i32(runtime, context, argument, &mut integer) };
        if status != OgmaStatus::OK {
            return status;
        }
        let mut value = OgmaHandle::default();
        // SAFETY: Runtime/context are borrowed for this callback invocation.
        let status =
            unsafe { ogma_context_create_number(runtime, context, f64::from(integer), &mut value) };
        if status != OgmaStatus::OK {
            return status;
        }
        // SAFETY: completion points to writable dispatcher-owned storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value,
            })
        };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_boolean_echo(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: the dispatcher supplies a readable array of argument handles.
        let argument = unsafe { *arguments };
        let mut boolean = 0_u8;
        // SAFETY: the callback receives the active Runtime/Context pair.
        let status = unsafe { ogma_context_get_boolean(runtime, context, argument, &mut boolean) };
        if status != OgmaStatus::OK {
            return status;
        }
        let mut value = OgmaHandle::default();
        // SAFETY: the callback receives the active Runtime/Context pair.
        let status = unsafe { ogma_context_create_boolean(runtime, context, boolean, &mut value) };
        if status != OgmaStatus::OK {
            return status;
        }
        // SAFETY: out_completion is writable dispatcher-owned storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value,
            })
        };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_panics(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        _arguments: *const OgmaHandle,
        _arguments_len: usize,
        _out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        panic!("C-unwind host callback panic must be contained");
    }

    #[test]
    fn canonical_c_callback_reads_and_returns_boolean_values() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            84,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_boolean_echo,
            std::ptr::null_mut(),
        );
        // SAFETY: callback has static lifetime and no user data.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register Boolean callback")
        };
        let report = context
            .execute(
                "fn_host_call",
                &[Value::boolean(true)],
                ExecutionRequest::default(),
            )
            .expect("C Boolean conversion roundtrip");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn checked_c_number_to_i32_conversion_maps_fractional_values_to_throw() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            82,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_get_i32,
            std::ptr::null_mut(),
        );
        // SAFETY: callback has static lifetime and no user data.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register C callback")
        };
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.5)],
                ExecutionRequest::default(),
            )
            .expect("conversion errors are script Throw completions");
        let ExecutionCompletion::Throw(message) = report.completion else {
            panic!("fractional Number must fail checked i32 conversion");
        };
        let text = String::from_utf16(
            &context
                .read_string_utf16(message)
                .expect("RangeError string"),
        )
        .expect("valid RangeError text");
        assert!(text.starts_with("RangeError:"));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn c_unwind_callback_panics_are_contained_before_returning_to_the_interpreter() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            83,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_panics,
            std::ptr::null_mut(),
        );
        // SAFETY: callback has static lifetime and no user data.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register panicking C callback")
        };
        let result = context.execute(
            "fn_host_call",
            &[Value::number(1.0)],
            ExecutionRequest::default(),
        );
        assert!(matches!(
            result,
            Err(ContextError::Interpreter(
                InterpreterError::HostCallbackPanicked
            ))
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn abi_negotiation_c_entrypoint_validates_output_and_features() {
        let null_status = unsafe {
            ogma_abi_negotiate(
                ABI_VERSION,
                ABI_MINOR,
                FEATURE_CALLBACKS,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(null_status, OgmaStatus::INVALID_ARGUMENT);

        let mut version = OgmaAbiVersion::default();
        let accepted =
            unsafe { ogma_abi_negotiate(ABI_VERSION, ABI_MINOR, FEATURE_CALLBACKS, &mut version) };
        assert_eq!(accepted, OgmaStatus::OK);
        assert_eq!(version, OgmaAbiVersion::current());

        let rejected =
            unsafe { ogma_abi_negotiate(ABI_VERSION, ABI_MINOR, 1_u64 << 63, &mut version) };
        assert_eq!(rejected, OgmaStatus::UNSUPPORTED_FEATURE);
    }

    #[test]
    fn capability_denial_is_a_javascript_throw_completion() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        context
            .register_host_function(
                HostFunctionDescriptor::new(2, "benchmark.host.echo").requiring_capabilities(0b10),
                |_call, _arguments| Ok(HostCallCompletion::Normal(Value::undefined())),
            )
            .expect("register capability");
        context.set_capabilities(0b01);
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(1.0)],
                ExecutionRequest::default(),
            )
            .expect("denial is script completion");
        let ExecutionCompletion::Throw(message) = report.completion else {
            panic!("capability denial must propagate as Throw");
        };
        assert!(
            !context
                .read_string_utf16(message)
                .expect("throw string")
                .is_empty()
        );
    }

    unsafe extern "C-unwind" fn c_generic_echo(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: the host dispatcher supplies a readable slice for arguments_len.
        let argument = unsafe { *arguments };
        if !user_data.is_null() {
            // SAFETY: the test host keeps this output slot alive until unregister.
            unsafe { (user_data.cast::<OgmaHandle>()).write(argument) };
        }
        let mut number = 0.0;
        // Force GC while the argument handle is still callback-scoped.
        // SAFETY: callback receives its active Runtime and Context handles.
        let collection_status = unsafe { ogma_context_collect_unrooted(runtime, context) };
        if collection_status != OgmaStatus::OK {
            return collection_status;
        }
        // SAFETY: callback receives its active Runtime and Context handles.
        let read_status =
            unsafe { ogma_context_get_number(runtime, context, argument, &mut number) };
        if read_status != OgmaStatus::OK {
            return read_status;
        }
        let mut result = OgmaHandle::default();
        // SAFETY: callback receives its active Runtime and Context handles.
        let create_status =
            unsafe { ogma_context_create_number(runtime, context, number + 11.0, &mut result) };
        if create_status != OgmaStatus::OK {
            return create_status;
        }
        let completion = OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value: result,
        };
        // SAFETY: the host dispatcher supplies writable completion storage.
        unsafe { out_completion.write(completion) };
        OgmaStatus::OK
    }

    static NATIVE_CALLBACK_ERROR_MODE: u8 = 1;
    static NATIVE_CALLBACK_PANIC_MODE: u8 = 2;

    #[derive(Default)]
    struct CNativeReentrantCapture {
        completion: Option<OgmaExecutionCompletionV1>,
        debug_poll: bool,
        cancellation: Option<CancellationToken>,
        host_capability_identity: Option<u64>,
    }

    unsafe extern "C-unwind" fn c_host_constructor(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: the dispatcher supplies one readable callback-scoped handle.
        let argument = unsafe { *arguments };
        // Collect from inside the registered host constructor. Its receiver and
        // argument must remain rooted for the entire host callback.
        // SAFETY: supplied by the active host callback.
        let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
        if status != OgmaStatus::OK {
            return status;
        }
        let mut this_value = OgmaHandle::default();
        // SAFETY: the host callback's constructor receiver is callback-scoped.
        let status = unsafe { ogma_context_get_this_value(runtime, context, &mut this_value) };
        if status != OgmaStatus::OK {
            return status;
        }
        let context_handle = context;
        let property_key = b"hostValue";
        // SAFETY: this_value and argument are live callback-scoped handles;
        // context_handle and property_key remain readable for the call.
        let status = unsafe {
            ogma_context_set_property(
                runtime,
                std::ptr::addr_of!(context_handle),
                std::ptr::addr_of!(this_value),
                std::ptr::addr_of!(argument),
                property_key.as_ptr(),
                property_key.len(),
            )
        };
        if status != OgmaStatus::OK {
            return status;
        }
        let mut primitive = OgmaHandle::default();
        // SAFETY: the active callback owns its Runtime/Context and output slot.
        let status = unsafe { ogma_context_create_number(runtime, context, 99.0, &mut primitive) };
        if status != OgmaStatus::OK {
            return status;
        }
        // Returning a primitive must not replace the constructor instance.
        // SAFETY: the VM supplies writable completion storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: primitive,
            });
        }
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_native_reentrant_construct(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 2 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: the registry supplies a callback-scoped slice with two entries.
        let arguments = unsafe { std::slice::from_raw_parts(arguments, arguments_len) };
        let mut capture = if user_data.is_null() {
            None
        } else {
            // SAFETY: this test callback is registered with a live mutable capture
            // owned by the synchronous caller for the duration of this callback.
            Some(unsafe { &mut *user_data.cast::<CNativeReentrantCapture>() })
        };
        if let Some(capture) = capture.as_deref_mut() {
            capture.completion = None;
            if let Some(cancellation) = &capture.cancellation {
                cancellation.cancel();
            }
        }
        // The callback-scoped constructor and argument roots must remain valid
        // when collection occurs before the nested construction operation.
        // SAFETY: these are the active callback's Runtime and Context handles.
        let collect = unsafe { ogma_context_collect_unrooted(runtime, context) };
        if collect != OgmaStatus::OK {
            return collect;
        }
        let mut nested = OgmaExecutionCompletionV1::default();
        // SAFETY: callback-scoped handles stay live until this callback returns.
        let status = unsafe {
            ogma_context_construct(
                runtime,
                context,
                arguments[0],
                std::ptr::addr_of!(arguments[1]),
                1,
                &mut nested,
            )
        };
        if status != OgmaStatus::OK {
            return status;
        }
        if let Some(capture) = capture.as_deref_mut() {
            capture.completion = Some(nested);
        }
        let completion = match nested.kind {
            EXECUTION_COMPLETION_RETURN => OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: nested.value,
            },
            EXECUTION_COMPLETION_THROW => OgmaCompletion {
                kind: COMPLETION_THROW,
                reserved: 0,
                value: nested.value,
            },
            EXECUTION_COMPLETION_INTERRUPTED => {
                let Some(_capture) = capture else {
                    return OgmaStatus::REENTRANCY_LIMIT;
                };
                // OgmaCompletion intentionally carries only Normal/Throw. Keep
                // the richer nested interruption record in the native caller's
                // capture and return a callback-scoped placeholder, allowing the
                // shared Runtime state to surface cancellation/deadline/fuel when
                // execution resumes after this host callback.
                OgmaCompletion {
                    kind: COMPLETION_NORMAL,
                    reserved: 0,
                    value: arguments[1],
                }
            }
            _ => return OgmaStatus::INVALID_COMPLETION,
        };
        // SAFETY: the VM supplies writable host-completion storage.
        unsafe { out_completion.write(completion) };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_force_collect(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        _arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments_len != 0 || out_completion.is_null() {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: supplied by the active host callback.
        let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
        if status != OgmaStatus::OK {
            return status;
        }
        let mut this_value = OgmaHandle::default();
        // SAFETY: callback receives the active receiver, which is a valid rooted value.
        let status = unsafe { ogma_context_get_this_value(runtime, context, &mut this_value) };
        if status != OgmaStatus::OK {
            return status;
        }
        // SAFETY: the VM supplies writable host-completion storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: this_value,
            });
        }
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_native_reentrant_host_call(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        user_data: *mut c_void,
    ) -> OgmaStatus {
        if out_completion.is_null()
            || arguments_len > MAX_C_CALLBACK_HANDLES
            || (arguments_len != 0 && arguments.is_null())
        {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        let capability_identity = if user_data.is_null() {
            stable_host_capability_identity("native.host.echo")
        } else {
            // SAFETY: tests provide a live capture for the synchronous callback.
            unsafe {
                (*user_data.cast::<CNativeReentrantCapture>())
                    .host_capability_identity
                    .unwrap_or_else(|| stable_host_capability_identity("native.host.echo"))
            }
        };
        let mut nested = OgmaExecutionCompletionV1::default();
        // SAFETY: this C callback is active; its arguments are callback-scoped
        // handles and the completion output remains writable until return.
        let status = unsafe {
            ogma_context_host_call(
                runtime,
                context,
                capability_identity,
                arguments,
                arguments_len,
                &mut nested,
            )
        };
        if status != OgmaStatus::OK {
            return status;
        }
        if !user_data.is_null() {
            // SAFETY: tests register this adapter with a live mutable capture for
            // the synchronous callback duration.
            unsafe { (*user_data.cast::<CNativeReentrantCapture>()).completion = Some(nested) };
        }
        let completion = match nested.kind {
            EXECUTION_COMPLETION_RETURN => OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: nested.value,
            },
            EXECUTION_COMPLETION_THROW => OgmaCompletion {
                kind: COMPLETION_THROW,
                reserved: 0,
                value: nested.value,
            },
            // ABI 1.8 carries interruption in the existing reserved word without
            // changing the C record size. The dispatcher validates the descriptor
            // minor before accepting this completion kind.
            EXECUTION_COMPLETION_INTERRUPTED => OgmaCompletion {
                kind: COMPLETION_INTERRUPTED,
                reserved: nested.interruption,
                value: OgmaHandle::default(),
            },
            _ => return OgmaStatus::INVALID_COMPLETION,
        };
        // SAFETY: caller supplied writable output storage.
        unsafe { out_completion.write(completion) };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_native_reentrant_call(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        arguments: *const OgmaHandle,
        arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        user_data: *mut c_void,
    ) -> OgmaStatus {
        if arguments.is_null() || out_completion.is_null() || arguments_len != 2 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        let is_error_or_panic_marker = user_data
            == std::ptr::addr_of!(NATIVE_CALLBACK_ERROR_MODE)
                .cast_mut()
                .cast::<c_void>()
            || user_data
                == std::ptr::addr_of!(NATIVE_CALLBACK_PANIC_MODE)
                    .cast_mut()
                    .cast::<c_void>();
        let debug_poll = !user_data.is_null()
            && !is_error_or_panic_marker
            // SAFETY: non-null user_data other than the static error/panic sentinels
            // is a live CNativeReentrantCapture owned by this synchronous test.
            && unsafe { (*user_data.cast::<CNativeReentrantCapture>()).debug_poll };
        // SAFETY: the registry supplies a callback-scoped slice with two entries.
        let arguments = unsafe { std::slice::from_raw_parts(arguments, arguments_len) };
        let mut this_value = OgmaHandle::default();
        // SAFETY: the active JavaScript host call owns the receiver for this callback.
        let this_status = unsafe { ogma_context_get_this_value(runtime, context, &mut this_value) };
        if this_status != OgmaStatus::OK {
            return this_status;
        }
        // The live map includes all three boxed inputs. The Number handle is a
        // valid live slot even though the Heap does not trace it as a GC reference.
        let live_entry = [0_u32, 1_u32, 2_u32];
        let safepoints = [OgmaNativeSafepointMapV1 {
            struct_size: std::mem::size_of::<OgmaNativeSafepointMapV1>() as u32,
            safepoint_id: 0,
            live_slot_count: 3,
            reserved: 0,
            live_slots: live_entry.as_ptr(),
        }];
        let descriptor = OgmaNativeFrameDescriptorV1 {
            struct_size: std::mem::size_of::<OgmaNativeFrameDescriptorV1>() as u32,
            protocol_version: NATIVE_ROOT_PROTOCOL_VERSION,
            function_id: 0x6601,
            root_slot_count: 3,
            safepoint_count: 1,
            safepoints: safepoints.as_ptr(),
        };
        let roots = [
            OgmaNativeRootSlotV1 {
                slot: 0,
                reserved: 0,
                value: arguments[0],
            },
            OgmaNativeRootSlotV1 {
                slot: 1,
                reserved: 0,
                value: this_value,
            },
            OgmaNativeRootSlotV1 {
                slot: 2,
                reserved: 0,
                value: arguments[1],
            },
        ];
        let mut frame = OgmaNativeFrameHandle::default();
        // SAFETY: all descriptor, map and root arrays outlive each ABI call.
        let enter = unsafe {
            ogma_native_frame_enter(
                runtime,
                &context,
                &descriptor,
                0,
                roots.as_ptr(),
                roots.len(),
                &mut frame,
            )
        };
        if enter != OgmaStatus::OK {
            return enter;
        }

        // Force a real Runtime collection while the callee, receiver and
        // immediate Number handle are all present in the published live-value map.
        // SAFETY: frame and roots belong to this active callback.
        let collected = unsafe {
            ogma_native_frame_safepoint(
                runtime,
                &context,
                &frame,
                0,
                NATIVE_SAFEPOINT_COLLECT,
                roots.as_ptr(),
                roots.len(),
            )
        };
        if collected != OgmaStatus::OK {
            return collected;
        }

        // Exercise the ABI 1.3 budget poll against this live three-slot value map.
        // An oversized chunk must fail before charging; a bounded poll must
        // publish the exact same roots and report a defined interruption code.
        let mut rejected_interruption = u32::MAX;
        // SAFETY: frame, roots and output storage belong to this active callback.
        let rejected_poll = unsafe {
            ogma_native_frame_poll(
                runtime,
                &context,
                &frame,
                0,
                roots.as_ptr(),
                roots.len(),
                u64::MAX,
                1,
                &mut rejected_interruption,
            )
        };
        if rejected_poll != OgmaStatus::OUT_OF_RANGE || rejected_interruption != u32::MAX {
            return OgmaStatus::CALLBACK_ERROR;
        }
        let mut interruption = u32::MAX;
        // SAFETY: this is the same active frame and exact root-slot set.
        let poll = if debug_poll {
            // The ordinary ABI poll must route through the registered debugger
            // safepoint map when execute_debugged has attached a DebuggerSession.
            // The final native offset is resolved by function/safepoint identity;
            // generated code does not guess or duplicate backend instruction offsets.
            unsafe {
                ogma_native_frame_poll(
                    runtime,
                    &context,
                    &frame,
                    0,
                    roots.as_ptr(),
                    roots.len(),
                    0,
                    1,
                    &mut interruption,
                )
            }
        } else {
            // SAFETY: this is the same active frame and exact root-slot set.
            unsafe {
                ogma_native_frame_poll(
                    runtime,
                    &context,
                    &frame,
                    0,
                    roots.as_ptr(),
                    roots.len(),
                    0,
                    1,
                    &mut interruption,
                )
            }
        };
        if poll != OgmaStatus::OK || interruption != EXECUTION_INTERRUPTION_NONE {
            return OgmaStatus::CALLBACK_ERROR;
        }

        if user_data
            == std::ptr::addr_of!(NATIVE_CALLBACK_ERROR_MODE)
                .cast_mut()
                .cast::<c_void>()
        {
            // Leave the native frame registered: ActiveCContextGuard must remove
            // the GC root frame and its mixed execution-stack entry on transport error.
            return OgmaStatus::CALLBACK_ERROR;
        }
        if user_data
            == std::ptr::addr_of!(NATIVE_CALLBACK_PANIC_MODE)
                .cast_mut()
                .cast::<c_void>()
        {
            // The C-unwind callback boundary must catch this panic and run the
            // same reverse-order native-frame cleanup before returning to the VM.
            panic!("intentional native callback panic while native frame is active");
        }

        if debug_poll {
            // The debugger resumes while the native shadow-root frame is still live.
            // Force another owner-thread collection before re-entering JavaScript.
            // SAFETY: the native frame and its exact OGM-65 root map remain active.
            let collected_after_resume = unsafe {
                ogma_native_frame_safepoint(
                    runtime,
                    &context,
                    &frame,
                    0,
                    NATIVE_SAFEPOINT_COLLECT,
                    roots.as_ptr(),
                    roots.len(),
                )
            };
            if collected_after_resume != OgmaStatus::OK {
                return collected_after_resume;
            }
        }

        let mut nested = OgmaExecutionCompletionV1::default();
        let call_status = if collected == OgmaStatus::OK {
            // SAFETY: callee and receiver references are rooted in the active frame;
            // the immediate argument remains present in the exact boxed-value map.
            unsafe {
                ogma_context_call(
                    runtime,
                    context,
                    arguments[0],
                    this_value,
                    std::ptr::addr_of!(arguments[1]),
                    1,
                    &mut nested,
                )
            }
        } else {
            collected
        };

        // The completion handle remains callback-rooted independently of the
        // native frame and is transferred to the outer callback completion.
        // SAFETY: this frame was entered above and is still the top frame.
        let leave = unsafe { ogma_native_frame_leave(runtime, &context, &frame) };
        if call_status != OgmaStatus::OK {
            return call_status;
        }
        if leave != OgmaStatus::OK {
            return leave;
        }

        if nested.struct_size as usize != std::mem::size_of::<OgmaExecutionCompletionV1>()
            || nested.reserved != 0
        {
            return OgmaStatus::INVALID_COMPLETION;
        }
        let capture = if user_data.is_null() {
            None
        } else {
            // SAFETY: this test callback is registered with a live mutable
            // CNativeReentrantCapture owned by the synchronous test scope.
            let capture = unsafe { &mut *user_data.cast::<CNativeReentrantCapture>() };
            capture.completion = Some(nested);
            Some(capture)
        };
        if nested.kind == EXECUTION_COMPLETION_INTERRUPTED {
            let Some(_capture) = capture else {
                return OgmaStatus::REENTRANCY_LIMIT;
            };
            // The C host callback completion record has only Normal/Throw.
            // Preserve the interruption record for the native caller, return a
            // borrowed callback value, and let the parent execution poll its
            // shared cancellation/deadline token after callback return.
            // SAFETY: the dispatcher provides writable completion storage and
            // arguments[1] remains callback-rooted until this function returns.
            unsafe {
                out_completion.write(OgmaCompletion {
                    kind: COMPLETION_NORMAL,
                    reserved: 0,
                    value: arguments[1],
                })
            };
            return OgmaStatus::OK;
        }
        let kind = match nested.kind {
            EXECUTION_COMPLETION_RETURN => COMPLETION_NORMAL,
            EXECUTION_COMPLETION_THROW => COMPLETION_THROW,
            _ => return OgmaStatus::INVALID_COMPLETION,
        };
        // SAFETY: the host dispatcher provides writable completion storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind,
                reserved: 0,
                value: nested.value,
            })
        };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_generic_two_args_unexpected(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        _arguments: *const OgmaHandle,
        _arguments_len: usize,
        _out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        OgmaStatus::CALLBACK_ERROR
    }

    unsafe extern "C-unwind" fn c_abi_1_7_interrupted_completion(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        _arguments: *const OgmaHandle,
        _arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if out_completion.is_null() {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // ABI 1.8 introduced this tag; an ABI 1.7 registration must reject it.
        // SAFETY: caller supplied writable completion storage.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_INTERRUPTED,
                reserved: EXECUTION_INTERRUPTION_CANCELLED,
                value: OgmaHandle::default(),
            })
        };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_invalid_completion(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        _arguments: *const OgmaHandle,
        _arguments_len: usize,
        out_completion: *mut OgmaCompletion,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if out_completion.is_null() {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // Return/Break/Continue are script completions, not valid host callback results.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_RETURN,
                reserved: 0,
                value: OgmaHandle::default(),
            })
        };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_primitive_type_mismatch(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        _left: f64,
        _right: f64,
        _out_result: *mut f64,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        OgmaStatus::TYPE_MISMATCH
    }

    unsafe extern "C-unwind" fn c_primitive_add(
        _runtime: *const OgmaRuntime,
        _context: OgmaContextHandle,
        left: f64,
        right: f64,
        out_result: *mut f64,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if out_result.is_null() {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        // SAFETY: caller passes a writable f64 output slot.
        unsafe { out_result.write(left + right) };
        OgmaStatus::OK
    }

    unsafe extern "C-unwind" fn c_number_handle_add(
        runtime: *const OgmaRuntime,
        context: OgmaContextHandle,
        left: OgmaHandle,
        right: OgmaHandle,
        out_result: *mut f64,
        _user_data: *mut c_void,
    ) -> OgmaStatus {
        if out_result.is_null() {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        let mut left_number = 0.0;
        let mut right_number = 0.0;
        // SAFETY: callback receives its active Runtime and Context handles.
        let left_status =
            unsafe { ogma_context_get_number(runtime, context, left, &mut left_number) };
        if left_status != OgmaStatus::OK {
            return left_status;
        }
        // SAFETY: callback receives its active Runtime and Context handles.
        let right_status =
            unsafe { ogma_context_get_number(runtime, context, right, &mut right_number) };
        if right_status != OgmaStatus::OK {
            return right_status;
        }
        // SAFETY: caller passes a writable f64 output slot.
        unsafe { out_result.write(left_number + right_number) };
        OgmaStatus::OK
    }

    fn host_call_two_args_artifacts() -> Vec<Vec<u8>> {
        let document: FunctionDocument = from_str(include_str!(
            "../../../tests/core-ir/fixtures/positive-host-call-two-args.json"
        ))
        .expect("two-argument host-call fixture");
        ogma_compiler::bytecode::compile_functions(&[document])
            .expect("two-argument Core IR fixture compiles to OGMB")
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn c_host_descriptor(
        name: &[u8],
        function_id: u64,
        signature: u32,
        signature_id: u64,
        primitive_f64_thunk: Option<OgmaPrimitiveF64Thunk>,
        number_handle_f64_thunk: Option<OgmaNumberHandleF64Thunk>,
        generic_callback: OgmaHostCallback,
        user_data: *mut c_void,
    ) -> OgmaHostFunctionDescriptor {
        let mut inline_name = [0_u8; 128];
        inline_name[..name.len()].copy_from_slice(name);
        OgmaHostFunctionDescriptor {
            struct_size: std::mem::size_of::<OgmaHostFunctionDescriptor>() as u32,
            descriptor_version: DESCRIPTOR_VERSION,
            abi_major: ABI_VERSION,
            abi_minor: ABI_MINOR,
            reserved: 0,
            function_id,
            name: inline_name,
            name_len: name.len() as u16,
            reserved_name: 0,
            signature,
            signature_id,
            effects: 0,
            reserved_effects: 0,
            required_capabilities: 0,
            primitive_f64_thunk,
            number_handle_f64_thunk,
            generic_callback: Some(generic_callback),
            user_data,
        }
    }

    #[test]
    fn nested_native_frames_report_busy_for_a_valid_non_top_frame() {
        let runtime = OgmaRuntime::new(0x6500);
        let outer = OgmaNativeFrameHandle {
            opaque: [1, 2, 3, 1, NATIVE_ROOT_PROTOCOL_VERSION as u64],
        };
        let inner = OgmaNativeFrameHandle {
            opaque: [1, 2, 4, 1, NATIVE_ROOT_PROTOCOL_VERSION as u64],
        };
        let foreign = OgmaNativeFrameHandle {
            opaque: [1, 2, 99, 1, NATIVE_ROOT_PROTOCOL_VERSION as u64],
        };
        runtime
            .native_frame_stacks
            .borrow_mut()
            .push(vec![outer, inner]);

        assert_eq!(
            require_top_native_frame(&runtime, outer),
            Err(OgmaStatus::BUSY),
            "an active outer frame is blocked by the nested frame, not stale"
        );
        assert_eq!(require_top_native_frame(&runtime, inner), Ok(()));
        assert_eq!(
            require_top_native_frame(&runtime, foreign),
            Err(OgmaStatus::STALE_HANDLE)
        );

        // A re-entrant callback gets its own stack, but the parent's native
        // frame remains active and must still be reported as BUSY, not stale.
        let nested_callback_frame = OgmaNativeFrameHandle {
            opaque: [1, 2, 5, 1, NATIVE_ROOT_PROTOCOL_VERSION as u64],
        };
        runtime
            .native_frame_stacks
            .borrow_mut()
            .push(vec![nested_callback_frame]);
        assert_eq!(
            require_top_native_frame(&runtime, outer),
            Err(OgmaStatus::BUSY)
        );
        assert_eq!(
            require_top_native_frame(&runtime, nested_callback_frame),
            Ok(())
        );

        runtime.native_frame_stacks.borrow_mut().pop();
        runtime
            .native_frame_stacks
            .borrow_mut()
            .last_mut()
            .expect("callback frame stack")
            .pop();
        assert_eq!(require_top_native_frame(&runtime, outer), Ok(()));
    }

    #[test]
    fn native_to_interpreter_construct_preserves_prototype_closure_roots_and_completion() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .load_module(compile_source(
                r#"
                    function makeValueConstructor(delta) {
                        function ValueConstructor(value) {
                            globalThis.forceCollect();
                            this.value = value + delta;
                        }
                        return ValueConstructor;
                    }
                    function makeObjectConstructor(delta) {
                        return function(value) {
                            globalThis.forceCollect();
                            return { value: value + delta, overridden: true };
                        };
                    }
                    function makePrimitiveConstructor(delta) {
                        function PrimitiveConstructor(value) {
                            globalThis.forceCollect();
                            this.value = value + delta;
                            return 99;
                        }
                        return PrimitiveConstructor;
                    }
                    function makeThrowingConstructor(delta) {
                        return function(value) {
                            globalThis.forceCollect();
                            throw value + delta;
                        };
                    }
                "#,
            ))
            .expect("constructor owner module verifies");
        let owner_functions = context.functions().expect("constructor owner functions");
        let maker_ids = [
            "makeValueConstructor",
            "makeObjectConstructor",
            "makePrimitiveConstructor",
            "makeThrowingConstructor",
        ]
        .map(|name| {
            owner_functions
                .iter()
                .find(|function| function.name == name)
                .unwrap_or_else(|| panic!("missing constructor maker {name}"))
                .id
                .clone()
        });

        let mut constructors = Vec::new();
        for maker in maker_ids {
            let value = match context
                .execute(&maker, &[Value::number(7.0)], ExecutionRequest::default())
                .expect("constructor maker executes")
                .completion
            {
                ExecutionCompletion::Return(value) => value,
                completion => panic!("expected constructor maker return, got {completion:?}"),
            };
            constructors.push(
                context
                    .persist_function(value)
                    .expect("persist constructor closure"),
            );
        }

        // Function objects own their prototype property. Keep the prototype
        // externally rooted only while installing the edge; after that the
        // constructor's FunctionData must retain it across the forced GC below.
        let mut prototype_roots = Vec::new();
        for (constructor_index, kind) in [(0, 77.0), (2, 88.0)] {
            let prototype = context
                .create_object()
                .expect("allocate constructor prototype");
            let prototype_root = context
                .persist_object(prototype)
                .expect("root constructor prototype while installing it");
            context
                .define_own_data_property(prototype, "kind", Value::number(kind))
                .expect("define inherited constructor prototype property");
            let constructor = context
                .resolve_function(constructors[constructor_index])
                .expect("resolve constructor for prototype installation");
            context
                .set_property(constructor, "prototype", prototype)
                .expect("assign constructor prototype property");
            prototype_roots.push(prototype_root);
        }

        context
            .load_module(compile_source(
                "function invokeNativeConstructor(target, value) { return globalThis.nativeConstruct(target, value); }",
            ))
            .expect("caller module verifies independently from constructor closures");
        let caller = context
            .functions()
            .expect("caller functions")
            .into_iter()
            .find(|function| function.name == "invokeNativeConstructor")
            .expect("native constructor caller entry")
            .id;

        let mut construct_descriptor = c_host_descriptor(
            b"ogma.native.construct",
            0x6610,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_construct,
            std::ptr::null_mut(),
        );
        construct_descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: the C callback has static lifetime and null user data.
        let construct_slot = unsafe {
            context
                .register_c_host_function(&construct_descriptor)
                .expect("register reentrant constructor bridge")
        };
        let construct_bridge = context
            .create_host_function(construct_slot)
            .expect("create reentrant constructor bridge");
        let construct_value = context
            .resolve(construct_bridge)
            .expect("resolve constructor bridge");
        let global = context.global_this().expect("globalThis");
        context
            .define_own_data_property(global, "nativeConstruct", construct_value)
            .expect("install native constructor bridge");

        let mut host_constructor_descriptor = c_host_descriptor(
            b"ogma.native.hostConstructor",
            0x6612,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_host_constructor,
            std::ptr::null_mut(),
        );
        host_constructor_descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW;
        // SAFETY: the registered callback has static lifetime and null user data.
        let host_constructor_slot = unsafe {
            context
                .register_c_host_function(&host_constructor_descriptor)
                .expect("register constructable native host function")
        };
        let host_constructor_bridge = context
            .create_host_function(host_constructor_slot)
            .expect("create host constructor function");
        let host_constructor_value = context
            .resolve(host_constructor_bridge)
            .expect("resolve host constructor function");
        let host_constructor_root = context
            .persist_function(host_constructor_value)
            .expect("persist host constructor function");

        let mut collect_descriptor = c_host_descriptor(
            b"ogma.forceCollect",
            0x6611,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_force_collect,
            std::ptr::null_mut(),
        );
        collect_descriptor.effects = EFFECT_MAY_GC;
        // SAFETY: the C callback has static lifetime and null user data.
        let collect_slot = unsafe {
            context
                .register_c_host_function(&collect_descriptor)
                .expect("register forced collection callback")
        };
        let collect_bridge = context
            .create_host_function(collect_slot)
            .expect("create forced collection callback");
        let collect_value = context
            .resolve(collect_bridge)
            .expect("resolve GC callback");
        context
            .define_own_data_property(global, "forceCollect", collect_value)
            .expect("install forced collection callback");

        let invoke = |context: &mut Context<'_>, constructor: PersistentFunctionHandle| {
            let constructor = context
                .resolve_function(constructor)
                .expect("resolve persistent constructor");
            context.execute(
                &caller,
                &[constructor, Value::number(5.0)],
                ExecutionRequest::default(),
            )
        };

        let value_instance = invoke(&mut context, constructors[0])
            .expect("ordinary closure constructor survives GC inside its body");
        let ExecutionCompletion::Return(value_instance) = value_instance.completion else {
            panic!("expected constructor instance");
        };
        assert_eq!(
            context
                .get_property(value_instance, "value")
                .expect("instance value")
                .as_number(),
            Some(12.0)
        );
        assert_eq!(
            context
                .get_property(value_instance, "kind")
                .expect("constructor prototype property survives collection and is inherited")
                .as_number(),
            Some(77.0)
        );

        let object_override = invoke(&mut context, constructors[1])
            .expect("object return override executes through native constructor bridge");
        let ExecutionCompletion::Return(object_override) = object_override.completion else {
            panic!("expected object return override");
        };
        assert_eq!(
            context
                .get_property(object_override, "value")
                .expect("override object value")
                .as_number(),
            Some(12.0)
        );
        assert_eq!(
            context
                .get_property(object_override, "overridden")
                .expect("override marker")
                .as_boolean(),
            Some(true)
        );

        let primitive_override = invoke(&mut context, constructors[2])
            .expect("primitive constructor return falls back to the allocated instance");
        let ExecutionCompletion::Return(primitive_override) = primitive_override.completion else {
            panic!("expected allocated instance after primitive return");
        };
        assert_eq!(
            context
                .get_property(primitive_override, "value")
                .expect("instance field")
                .as_number(),
            Some(12.0)
        );
        assert_eq!(
            context
                .get_property(primitive_override, "kind")
                .expect("primitive-return instance inherits its constructor prototype")
                .as_number(),
            Some(88.0)
        );

        let thrown = invoke(&mut context, constructors[3])
            .expect("constructor Throw remains a JavaScript completion");
        assert!(matches!(
            thrown.completion,
            ExecutionCompletion::Throw(value) if value.as_number() == Some(12.0)
        ));

        let host_constructed = invoke(&mut context, host_constructor_root)
            .expect("registered C host Function is constructable through the same ABI");
        let ExecutionCompletion::Return(host_constructed) = host_constructed.completion else {
            panic!("expected host constructor instance");
        };
        assert_eq!(
            context
                .get_property(host_constructed, "hostValue")
                .expect("C host constructor writes through the shared Runtime property API")
                .as_number(),
            Some(5.0)
        );

        context
            .unregister_host_function(host_constructor_slot)
            .expect("unregister native host constructor");
        context
            .release(host_constructor_bridge)
            .expect("release native host constructor bridge root");
        context
            .release_function(host_constructor_root)
            .expect("release persistent native host constructor root");

        context
            .unregister_host_function(collect_slot)
            .expect("unregister force-collection callback");
        context
            .release(collect_bridge)
            .expect("release force-collection callback root");
        context
            .unregister_host_function(construct_slot)
            .expect("unregister native constructor callback");
        context
            .release(construct_bridge)
            .expect("release native constructor callback root");
        for constructor in constructors {
            context
                .release_function(constructor)
                .expect("release constructor root");
        }
        for prototype in prototype_roots {
            context
                .release_object(prototype)
                .expect("release constructor prototype root");
        }
    }

    #[test]
    fn native_to_interpreter_construct_preserves_interrupted_completion_and_unwinds_roots() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .load_module(compile_source(
                "function makeConstructor() { return function(value) { this.value = value; }; }",
            ))
            .expect("constructor module verifies");
        let maker = context
            .functions()
            .expect("constructor functions")
            .into_iter()
            .find(|function| function.name == "makeConstructor")
            .expect("constructor maker")
            .id;
        let constructor_value = match context
            .execute(&maker, &[], ExecutionRequest::default())
            .expect("constructor maker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => value,
            completion => panic!("expected constructor closure, got {completion:?}"),
        };
        let constructor = context
            .persist_function(constructor_value)
            .expect("persist constructor closure");
        context
            .load_module(compile_source(
                "function invokeNativeConstructor(target, value) { return globalThis.nativeConstruct(target, value); }",
            ))
            .expect("native constructor caller verifies");
        let caller = context
            .functions()
            .expect("caller functions")
            .into_iter()
            .find(|function| function.name == "invokeNativeConstructor")
            .expect("caller entry")
            .id;

        let cancellation = CancellationToken::new();
        let mut capture = CNativeReentrantCapture::default();
        let mut descriptor = c_host_descriptor(
            b"ogma.native.construct-interrupted",
            0x6613,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_construct,
            std::ptr::addr_of_mut!(capture).cast::<c_void>(),
        );
        descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: the callback is static and capture remains alive through execute().
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register interrupted constructor bridge")
        };
        let bridge = context
            .create_host_function(slot)
            .expect("create interrupted constructor bridge");
        let bridge_value = context.resolve(bridge).expect("resolve constructor bridge");
        let global = context.global_this().expect("globalThis");
        context
            .define_own_data_property(global, "nativeConstruct", bridge_value)
            .expect("install constructor bridge");

        let non_constructor_report = context
            .execute(
                &caller,
                &[Value::number(4.0), Value::number(5.0)],
                ExecutionRequest::default(),
            )
            .expect("non-Function construction remains a JavaScript Throw completion");
        let non_constructor_error = match non_constructor_report.completion {
            ExecutionCompletion::Throw(value) => value,
            completion => panic!("expected non-Function TypeError completion, got {completion:?}"),
        };
        let error_message = String::from_utf16(
            &context
                .read_string_utf16(non_constructor_error)
                .expect("TypeError completion is a JavaScript string"),
        )
        .expect("TypeError message is valid UTF-16");
        assert_eq!(error_message, "TypeError: value is not a constructor");
        let non_constructor_completion = capture
            .completion
            .expect("C bridge records non-Function constructor completion");
        assert_eq!(non_constructor_completion.kind, EXECUTION_COMPLETION_THROW);

        capture.cancellation = Some(cancellation.clone());
        let report = context
            .execute(
                &caller,
                &[
                    context
                        .resolve_function(constructor)
                        .expect("resolve persistent constructor"),
                    Value::number(5.0),
                ],
                ExecutionRequest {
                    cancellation: Some(cancellation.clone()),
                    ..ExecutionRequest::default()
                },
            )
            .expect("nested constructor interruption remains an execution completion");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        let nested = capture
            .completion
            .expect("C bridge records nested constructor completion");
        assert_eq!(nested.kind, EXECUTION_COMPLETION_INTERRUPTED);
        assert_eq!(nested.interruption, EXECUTION_INTERRUPTION_CANCELLED);
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());

        context
            .unregister_host_function(slot)
            .expect("unregister interrupted constructor bridge");
        context
            .release(bridge)
            .expect("release interrupted constructor bridge root");
        context
            .release_function(constructor)
            .expect("release constructor root");
    }

    #[test]
    fn native_to_interpreter_call_preserves_receiver_closure_roots_and_mixed_throw_stack() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .load_module(compile_source(
                "function maker() { const offset = 7; return function(x) { return this.base + x + offset; }; } function throwingMaker() { return function(x) { throw this.base + x; }; }",
            ))
            .expect("closure owner module verifies");
        let owner_functions = context.functions().expect("closure functions");
        let maker = owner_functions
            .iter()
            .find(|function| function.name == "maker")
            .expect("maker entry")
            .id
            .clone();
        let throwing_maker = owner_functions
            .iter()
            .find(|function| function.name == "throwingMaker")
            .expect("throwingMaker entry")
            .id
            .clone();

        let target = match context
            .execute(&maker, &[], ExecutionRequest::default())
            .expect("maker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => context
                .persist_function(value)
                .expect("persist returned JavaScript closure"),
            completion => panic!("expected closure return, got {completion:?}"),
        };
        let throwing_target = match context
            .execute(&throwing_maker, &[], ExecutionRequest::default())
            .expect("throwingMaker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => context
                .persist_function(value)
                .expect("persist throwing JavaScript closure"),
            completion => panic!("expected throwing closure return, got {completion:?}"),
        };

        context
            .load_module(compile_source(
                "function caller(target) { const receiver = { base: 35 }; receiver.native = globalThis.nativeBridge; return receiver.native(target, 5); } function throwingCaller(target) { const receiver = { base: 35 }; receiver.native = globalThis.nativeBridge; return receiver.native(target, 5); }",
            ))
            .expect("interpreter caller module verifies");
        let caller_functions = context.functions().expect("caller functions");
        let caller = caller_functions
            .iter()
            .find(|function| function.name == "caller")
            .expect("caller entry")
            .id
            .clone();
        let throwing_caller = caller_functions
            .iter()
            .find(|function| function.name == "throwingCaller")
            .expect("throwingCaller entry")
            .id
            .clone();

        let mut descriptor = c_host_descriptor(
            b"ogma.native.reenter",
            0x6601,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_call,
            std::ptr::null_mut(),
        );
        descriptor.effects = EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW;
        // Re-entry without the declared effect must fail closed.
        // SAFETY: the static callback and null user_data outlive the registration.
        let denied_slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register callback without re-entry permission")
        };
        let denied_bridge = context
            .create_host_function(denied_slot)
            .expect("create denied native Function");
        let global = context.global_this().expect("globalThis");
        let denied_bridge_value = context
            .resolve(denied_bridge)
            .expect("resolve denied bridge");
        context
            .define_own_data_property(global, "nativeBridge", denied_bridge_value)
            .expect("install denied bridge");
        let target_value = context
            .resolve_function(target)
            .expect("resolve target closure");
        let denied = context.execute(&caller, &[target_value], ExecutionRequest::default());
        assert!(
            matches!(
                denied,
                Err(ContextError::Interpreter(
                    InterpreterError::HostCallbackFailed
                ))
            ),
            "re-entry without EFFECT_MAY_REENTER must fail closed: {denied:?}"
        );
        context
            .unregister_host_function(denied_slot)
            .expect("unregister denied native callback");
        context
            .release(denied_bridge)
            .expect("release denied bridge root");

        descriptor.effects |= EFFECT_MAY_REENTER;
        // SAFETY: the callback has static lifetime and user_data is null.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("register callback with re-entry permission")
        };
        let bridge = context
            .create_host_function(slot)
            .expect("create native Function");
        let bridge_value = context.resolve(bridge).expect("resolve native bridge");
        context
            .define_own_data_property(global, "nativeBridge", bridge_value)
            .expect("replace global native bridge");

        let target_value = context
            .resolve_function(target)
            .expect("resolve target closure");
        let returned = context
            .execute(&caller, &[target_value], ExecutionRequest::default())
            .expect("interpreter -> native callback -> foreign-module JS closure");
        assert!(matches!(
            returned.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(47.0)
        ));
        assert!(returned.stack_trace.is_empty());

        let throwing_value = context
            .resolve_function(throwing_target)
            .expect("resolve throwing closure");
        let thrown = context
            .execute(
                &throwing_caller,
                &[throwing_value],
                ExecutionRequest::default(),
            )
            .expect("nested JavaScript Throw remains a script completion");
        assert!(matches!(
            thrown.completion,
            ExecutionCompletion::Throw(value) if value.as_number() == Some(40.0)
        ));
        assert_eq!(
            thrown
                .stack_trace
                .iter()
                .map(|frame| frame.kind)
                .collect::<Vec<_>>(),
            vec![
                ExecutionFrameKind::Interpreter,
                ExecutionFrameKind::HostCallback,
                ExecutionFrameKind::Native,
                ExecutionFrameKind::Interpreter,
            ],
            "throw must retain the complete mixed interpreter/native call chain"
        );
        assert_eq!(thrown.stack_trace[1].function_id, "host:26113");
        assert_eq!(thrown.stack_trace[1].function_name, "ogma.native.reenter");
        assert!(
            thrown.stack_trace[1]
                .location
                .as_ref()
                .and_then(|location| location.source.as_ref())
                .is_some(),
            "the native callback frame must retain its source call site"
        );
        assert_eq!(thrown.stack_trace[2].function_id, "native:26113");
        assert!(
            thrown.stack_trace[2]
                .location
                .as_ref()
                .and_then(|location| location.source.as_ref())
                .is_some(),
            "the native frame must retain the call-site source metadata"
        );
        assert!(
            thrown
                .stack_trace
                .last()
                .is_some_and(|frame| frame.closure_context.is_some()),
            "the nested closure environment identity must remain in the trace"
        );

        #[cfg(any(debug_assertions, feature = "debugger"))]
        {
            // ABI 1.4 pauses inside the native C callback. The shared Debugger API
            // exposes native locals and the suspended interpreter caller in one stack.
            let mut debugger_capture = CNativeReentrantCapture {
                debug_poll: true,
                ..CNativeReentrantCapture::default()
            };
            let mut debug_descriptor = c_host_descriptor(
                b"ogma.native.reenter-debug",
                0x6606,
                SIGNATURE_GENERIC,
                SIGNATURE_ID_GENERIC,
                None,
                None,
                c_native_reentrant_call,
                std::ptr::addr_of_mut!(debugger_capture).cast::<c_void>(),
            );
            debug_descriptor.effects =
                EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
            // SAFETY: callback and static mode marker outlive this registration.
            let debug_slot = unsafe {
                context
                    .register_c_host_function(&debug_descriptor)
                    .expect("register native debugger C callback")
            };
            let debug_bridge = context
                .create_host_function(debug_slot)
                .expect("create native debugger bridge");
            let debug_bridge_value = context
                .resolve(debug_bridge)
                .expect("resolve native debugger bridge");
            context
                .define_own_data_property(global, "nativeBridge", debug_bridge_value)
                .expect("install native debugger bridge");

            let (mut debugger, debug_handle) = context
                .create_debugger_session()
                .expect("create owner-thread native debugger session");
            let native_source = DebugSourceFile {
                source_id: "native_source_ogm70".to_owned(),
                path: "src/native-callback.ts".to_owned(),
                language: "typescript".to_owned(),
                sha256: Some("b".repeat(64)),
            };
            let native_generation = CodeGeneration {
                id: "native_c_callback_codegen".to_owned(),
                version: "1.0.0".to_owned(),
            };
            debugger
                .register_native_debug_function(NativeDebugFunction {
                    function_id: 0x6601,
                    function_name: "native_reentrant_callback".to_owned(),
                    code_generation: native_generation.clone(),
                    backend: "test-native-callback".to_owned(),
                    target_triple: "test-host".to_owned(),
                    source_files: vec![native_source.clone()],
                    source_ranges: vec![NativeDebugRange {
                        start_offset: 0,
                        end_offset: 32,
                        location: SourceLocation {
                            origin: "user".to_owned(),
                            source_id: Some(native_source.source_id.clone()),
                            source_path: Some(native_source.path.clone()),
                            source_language: Some(native_source.language.clone()),
                            source_sha256: native_source.sha256.clone(),
                            start: Some(SourcePosition {
                                line: 11,
                                column: 1,
                            }),
                            end: Some(SourcePosition {
                                line: 11,
                                column: 30,
                            }),
                            reason: None,
                            scope_id: Some("scope_native_callback".to_owned()),
                            binding_ids: vec![
                                "binding_native_callee".to_owned(),
                                "binding_native_receiver".to_owned(),
                            ],
                            inline_chain: Vec::new(),
                        },
                    }],
                    safepoints: vec![NativeDebugSafepoint {
                        safepoint_id: 0,
                        native_offset: 16,
                        expected_live_slots: vec![0, 1, 2],
                    }],
                    bindings: vec![
                        NativeDebugBinding {
                            id: "binding_native_callee".to_owned(),
                            name: "callee".to_owned(),
                            mutable: false,
                            root_slot: Some(0),
                        },
                        NativeDebugBinding {
                            id: "binding_native_receiver".to_owned(),
                            name: "thisValue".to_owned(),
                            mutable: false,
                            root_slot: Some(1),
                        },
                    ],
                    separate_postmortem_symbols: false,
                })
                .expect("register native function/safepoint/source mapping");
            let native_breakpoint = debugger
                .set_breakpoint(
                    native_source.source_id.clone(),
                    11,
                    None,
                    native_source.sha256.clone(),
                    Some(native_generation),
                )
                .expect("register native source breakpoint");
            assert!(native_breakpoint.verified, "{native_breakpoint:?}");

            let debug_controller_handle = debug_handle.clone();
            let expected_caller_function_id = caller.clone();
            let debug_controller = std::thread::spawn(move || {
                let event = debug_controller_handle
                    .recv_event_timeout(Duration::from_secs(5))
                    .expect("native breakpoint event channel")
                    .expect("registered native source breakpoint stops at ABI 1.4 debug poll");
                assert!(matches!(
                    event,
                    DebuggerEvent::Stopped(StoppedEvent {
                        reason,
                        frame_id,
                        location: Some(_),
                        ..
                    }) if reason == "breakpoint" && frame_id.starts_with("native-frame-")
                ));

                let stack = debug_controller_handle
                    .get_stack()
                    .expect("native pause exposes the shared mixed execution stack");
                assert_eq!(stack.len(), 3);
                assert_eq!(stack[0].backend, "test-native-callback");
                assert_eq!(stack[1].backend, "host-callback");
                assert_eq!(stack[2].backend, "interpreter");
                assert_eq!(
                    stack[1].location, stack[2].location,
                    "the C/Rust callback transition keeps its original JS call-site source map"
                );

                let native_scopes = debug_controller_handle
                    .get_scopes(stack[0].id.clone())
                    .expect("native root-mapped locals are inspectable");
                let native_variables = native_scopes
                    .iter()
                    .flat_map(|scope| &scope.variables)
                    .collect::<Vec<_>>();
                assert!(native_variables.iter().any(|item| item.name == "callee"
                    && item.availability == "available"
                    && item.value.value_type == "function"));
                assert!(native_variables.iter().any(|item| item.name == "thisValue"
                    && item.availability == "available"
                    && item.value.value_type == "object"));

                let interpreter_scopes = debug_controller_handle
                    .get_scopes(stack[2].id.clone())
                    .expect("suspended interpreter caller remains inspectable at native pause");
                let interpreter_variables = interpreter_scopes
                    .iter()
                    .flat_map(|scope| &scope.variables)
                    .collect::<Vec<_>>();
                assert!(
                    interpreter_variables
                        .iter()
                        .any(|item| item.name == "target"
                            && item.availability == "available"
                            && item.value.value_type == "function"),
                    "caller parameter remains rooted in the live VM activation"
                );
                assert!(
                    interpreter_variables
                        .iter()
                        .any(|item| item.name == "receiver"
                            && item.availability == "available"
                            && item.value.value_type == "object"),
                    "caller local remains readable while nested native code is paused"
                );
                let receiver = debug_controller_handle
                    .evaluate_identifier(stack[2].id.clone(), "receiver")
                    .expect("identifier inspection supports the suspended interpreter frame");
                assert_eq!(receiver.value_type, "object");
                debug_controller_handle
                    .step_into()
                    .expect("step into the re-entered JavaScript closure from native code");
                let step_event = debug_controller_handle
                    .recv_event_timeout(Duration::from_secs(5))
                    .expect("native-to-interpreter step event channel")
                    .expect("step-into stops in the re-entered JavaScript closure");
                assert!(matches!(
                    step_event,
                    DebuggerEvent::Stopped(StoppedEvent {
                        reason,
                        frame_id,
                        location: Some(_),
                        ..
                    }) if reason == "step" && frame_id.starts_with("frame-")
                ));
                let stepped_stack = debug_controller_handle
                    .get_stack()
                    .expect("stepped mixed stack remains inspectable");
                assert_eq!(stepped_stack.len(), 4);
                assert_eq!(
                    stepped_stack[0].backend, "interpreter",
                    "step-into must transfer control from the native callback to the JS closure"
                );
                assert_eq!(stepped_stack[1].backend, "test-native-callback");
                assert_eq!(stepped_stack[2].backend, "host-callback");
                assert_eq!(stepped_stack[3].backend, "interpreter");
                debug_controller_handle.step_out().expect(
                    "step out of the re-entered JavaScript closure across the native callback",
                );
                let step_out_event = debug_controller_handle
                    .recv_event_timeout(Duration::from_secs(5))
                    .expect("native callback step-out event channel")
                    .expect("step-out returns to the original interpreter caller");
                assert!(matches!(
                    step_out_event,
                    DebuggerEvent::Stopped(StoppedEvent {
                        reason,
                        frame_id,
                        location: Some(_),
                        ..
                    }) if reason == "step" && frame_id.starts_with("frame-")
                ));
                let returned_stack = debug_controller_handle
                    .get_stack()
                    .expect("returned interpreter stack remains inspectable after native step-out");
                assert!(
                    !returned_stack.is_empty()
                        && returned_stack
                            .iter()
                            .all(|frame| frame.backend == "interpreter"),
                    "step-out must cross and remove the native/host transition frames: {returned_stack:?}"
                );
                assert_eq!(
                    returned_stack[0].function_id, expected_caller_function_id,
                    "step-out returns to the original caller function identity"
                );
                assert_eq!(returned_stack[0].function_name, "caller");
                debug_controller_handle
                    .resume()
                    .expect("resume the original interpreter caller after native step-out");
            });

            let debug_target = context
                .resolve_function(target)
                .expect("resolve target for native debugger acceptance");
            let debug_report = context
                .execute_debugged(
                    &caller,
                    &[debug_target],
                    ExecutionRequest::default(),
                    &mut debugger,
                )
                .expect("debugged interpreter -> C native callback -> JavaScript closure");
            debug_controller
                .join()
                .expect("native debugger controller joins");
            assert!(matches!(
                debug_report.completion,
                ExecutionCompletion::Return(value) if value.as_number() == Some(47.0)
            ));
            assert_eq!(
                debugger_capture
                    .completion
                    .expect("debug callback captures nested completion")
                    .kind,
                EXECUTION_COMPLETION_RETURN
            );
            context
                .unregister_host_function(debug_slot)
                .expect("unregister native debugger callback");
            context
                .release(debug_bridge)
                .expect("release native debugger bridge");
            context
                .define_own_data_property(global, "nativeBridge", bridge_value)
                .expect("restore non-debug native callback for remaining cleanup tests");
        }

        // A C transport error after native entry must still unwind both the
        // Runtime shadow-root frame and the mixed execution-journal entry.
        let mut error_descriptor = c_host_descriptor(
            b"ogma.native.transport-error",
            0x6602,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_call,
            std::ptr::addr_of!(NATIVE_CALLBACK_ERROR_MODE)
                .cast_mut()
                .cast(),
        );
        error_descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: callback and static mode marker outlive the registration.
        let error_slot = unsafe {
            context
                .register_c_host_function(&error_descriptor)
                .expect("register native transport-error callback")
        };
        let error_bridge = context
            .create_host_function(error_slot)
            .expect("create native transport-error Function");
        let error_bridge_value = context
            .resolve(error_bridge)
            .expect("resolve native transport-error Function");
        context
            .define_own_data_property(global, "nativeBridge", error_bridge_value)
            .expect("install native transport-error Function");
        let target_value = context
            .resolve_function(target)
            .expect("resolve target for native transport error");
        let transport_error =
            context.execute(&caller, &[target_value], ExecutionRequest::default());
        assert!(
            matches!(
                transport_error,
                Err(ContextError::Interpreter(
                    InterpreterError::HostCallbackFailed
                ))
            ),
            "native callback transport error must remain distinct from JS Throw: {transport_error:?}"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frame_roots, 0);
        assert!(context.native_frame_snapshots().is_empty());
        context
            .collect()
            .expect("collect after native transport-error cleanup");
        context
            .unregister_host_function(error_slot)
            .expect("unregister native transport-error callback");
        context
            .release(error_bridge)
            .expect("release native transport-error Function");

        // A C-unwind panic after the same native-frame/GC path must be caught
        // and must run identical cleanup before the interpreter regains control.
        let mut panic_descriptor = c_host_descriptor(
            b"ogma.native.panic",
            0x6603,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_call,
            std::ptr::addr_of!(NATIVE_CALLBACK_PANIC_MODE)
                .cast_mut()
                .cast(),
        );
        panic_descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: callback and static mode marker outlive the registration.
        let panic_slot = unsafe {
            context
                .register_c_host_function(&panic_descriptor)
                .expect("register native panic callback")
        };
        let panic_bridge = context
            .create_host_function(panic_slot)
            .expect("create native panic Function");
        let panic_bridge_value = context
            .resolve(panic_bridge)
            .expect("resolve native panic Function");
        context
            .define_own_data_property(global, "nativeBridge", panic_bridge_value)
            .expect("install native panic Function");
        let target_value = context
            .resolve_function(target)
            .expect("resolve target for native callback panic");
        let panic_result = context.execute(&caller, &[target_value], ExecutionRequest::default());
        assert!(
            matches!(
                panic_result,
                Err(ContextError::Interpreter(
                    InterpreterError::HostCallbackPanicked
                ))
            ),
            "C-unwind panic must be contained as HostCallbackPanicked: {panic_result:?}"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frame_roots, 0);
        assert!(context.native_frame_snapshots().is_empty());
        context
            .collect()
            .expect("collect after native panic cleanup");
        context
            .unregister_host_function(panic_slot)
            .expect("unregister native panic callback");
        context
            .release(panic_bridge)
            .expect("release native panic Function");

        // Exercise the C ABI completion record independently of the outer
        // two-tag host callback record. The nested JavaScript closure invokes
        // a Rust host service that cancels the shared token while the native
        // frame is active; ogma_context_call must return Interrupted(Cancelled).
        context
            .load_module(compile_source(
                "function cancelMaker() { return function(x) { globalThis.cancelInner(); return this.base + x; }; } function cancelCaller(target) { const receiver = { base: 35 }; receiver.native = globalThis.nativeBridge; return receiver.native(target, 5); }",
            ))
            .expect("cancellation transition module verifies");
        let cancel_functions = context.functions().expect("cancellation functions");
        let cancel_maker = cancel_functions
            .iter()
            .find(|function| function.name == "cancelMaker")
            .expect("cancelMaker entry")
            .id
            .clone();
        let cancel_caller = cancel_functions
            .iter()
            .find(|function| function.name == "cancelCaller")
            .expect("cancelCaller entry")
            .id
            .clone();
        let cancel_target = match context
            .execute(&cancel_maker, &[], ExecutionRequest::default())
            .expect("cancelMaker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => context
                .persist_function(value)
                .expect("persist cancellation closure"),
            completion => panic!("expected cancellation closure, got {completion:?}"),
        };
        let cancellation = CancellationToken::new();
        let inner_cancellation = cancellation.clone();
        let inner_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6604, "native.rust.cancel-inner"),
                move |_call, _arguments| {
                    inner_cancellation.cancel();
                    Ok(HostCallCompletion::Normal(Value::undefined()))
                },
            )
            .expect("register nested cancellation service");
        let inner_bridge = context
            .create_host_function(inner_slot)
            .expect("create nested cancellation Function");
        let inner_bridge_value = context
            .resolve(inner_bridge)
            .expect("resolve nested cancellation Function");
        context
            .define_own_data_property(global, "cancelInner", inner_bridge_value)
            .expect("install nested cancellation Function");
        let mut cancellation_capture = CNativeReentrantCapture::default();
        let mut cancellation_descriptor = c_host_descriptor(
            b"ogma.native.reenter-cancel",
            0x6605,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_call,
            std::ptr::addr_of_mut!(cancellation_capture).cast::<c_void>(),
        );
        cancellation_descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: callback and capture storage remain alive until unregistration.
        let cancellation_slot = unsafe {
            context
                .register_c_host_function(&cancellation_descriptor)
                .expect("register cancellation-aware C bridge")
        };
        let cancellation_bridge = context
            .create_host_function(cancellation_slot)
            .expect("create cancellation-aware bridge Function");
        let cancellation_bridge_value = context
            .resolve(cancellation_bridge)
            .expect("resolve cancellation-aware bridge Function");
        context
            .define_own_data_property(global, "nativeBridge", cancellation_bridge_value)
            .expect("install cancellation-aware bridge");
        let cancel_target_value = context
            .resolve_function(cancel_target)
            .expect("resolve cancellation closure");
        let cancelled = context
            .execute(
                &cancel_caller,
                &[cancel_target_value],
                ExecutionRequest {
                    cancellation: Some(cancellation.clone()),
                    ..ExecutionRequest::default()
                },
            )
            .expect("nested cancellation is an execution completion");
        assert!(matches!(
            cancelled.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        let nested_completion = cancellation_capture
            .completion
            .expect("C ABI recorded the nested completion");
        assert_eq!(
            nested_completion.struct_size as usize,
            std::mem::size_of::<OgmaExecutionCompletionV1>()
        );
        assert_eq!(nested_completion.kind, EXECUTION_COMPLETION_INTERRUPTED);
        assert_eq!(
            nested_completion.interruption,
            EXECUTION_INTERRUPTION_CANCELLED
        );
        assert_eq!(nested_completion.reserved, 0);
        assert_eq!(nested_completion.value, OgmaHandle::default());
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frame_roots, 0);
        assert!(context.native_frame_snapshots().is_empty());
        context
            .unregister_host_function(cancellation_slot)
            .expect("unregister cancellation bridge");
        context
            .release(cancellation_bridge)
            .expect("release cancellation bridge");
        context
            .unregister_host_function(inner_slot)
            .expect("unregister nested cancellation service");
        context
            .release(inner_bridge)
            .expect("release nested cancellation Function");
        context
            .release_function(cancel_target)
            .expect("release cancellation closure root");

        context
            .unregister_host_function(slot)
            .expect("unregister native callback");
        context.release(bridge).expect("release native bridge root");
        context
            .release_function(target)
            .expect("release target root");
        context
            .release_function(throwing_target)
            .expect("release throwing target root");
    }

    #[test]
    fn canonical_c_abi_layouts_match_the_m0_contract() {
        assert_eq!(std::mem::size_of::<OgmaAbiVersion>(), 24);
        assert_eq!(std::mem::size_of::<OgmaContextHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaRootScopeHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaPersistentHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaCallbackHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaCompletion>(), 48);
        assert_eq!(std::mem::size_of::<OgmaExecutionCompletionV1>(), 56);
        assert_eq!(std::mem::size_of::<OgmaHostFunctionDescriptor>(), 216);
        assert_eq!(std::mem::size_of::<HostFunctionSlot>(), 24);

        // ABI 1.1 native-root records are additive and have fixed C layouts.
        assert_eq!(std::mem::size_of::<OgmaNativeFrameHandle>(), 40);
        assert_eq!(std::mem::size_of::<OgmaNativeSafepointMapV1>(), 24);
        assert_eq!(std::mem::size_of::<OgmaNativeFrameDescriptorV1>(), 32);
        assert_eq!(std::mem::size_of::<OgmaNativeRootSlotV1>(), 48);
    }

    #[test]
    fn canonical_c_callback_dispatches_opaque_handles_and_expires_them_after_return() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let mut saved_argument = OgmaHandle::default();
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            42,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_generic_echo,
            (&mut saved_argument as *mut OgmaHandle).cast(),
        );
        // SAFETY: callback has static lifetime and user_data is alive to unregister.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("canonical ABI descriptor")
        };
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("C callback executes through the production Host registry");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));

        let mut ignored = 0.0;
        // SAFETY: the Runtime pointer and context token belong to this Context.
        let stale = unsafe {
            ogma_context_get_number(
                Rc::as_ptr(&context.runtime.abi_runtime),
                context.host_functions.context_handle,
                saved_argument,
                &mut ignored,
            )
        };
        assert_eq!(stale, OgmaStatus::STALE_HANDLE);
        context
            .unregister_host_function(slot)
            .expect("release callback registration");
    }

    #[test]
    fn canonical_primitive_thunk_dispatch_uses_the_typed_f64_path() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_two_args_artifacts())
            .expect("verified two-argument OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            43,
            SIGNATURE_F64_BINARY,
            SIGNATURE_ID_F64_BINARY,
            Some(c_primitive_add),
            None,
            c_generic_two_args_unexpected,
            std::ptr::null_mut(),
        );
        // SAFETY: static callbacks and null user_data satisfy the ABI contract.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("valid typed descriptor")
        };
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(19.0), Value::number(23.0)],
                ExecutionRequest::default(),
            )
            .expect("typed primitive host call");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn c_callback_transport_failure_is_not_reported_as_capability_denial() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_two_args_artifacts())
            .expect("verified two-argument OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            45,
            SIGNATURE_F64_BINARY,
            SIGNATURE_ID_F64_BINARY,
            Some(c_primitive_type_mismatch),
            None,
            c_generic_two_args_unexpected,
            std::ptr::null_mut(),
        );
        // SAFETY: both callbacks have static lifetime and user_data is null.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("valid typed descriptor")
        };
        let error = context
            .execute(
                "fn_host_call",
                &[Value::number(19.0), Value::number(23.0)],
                ExecutionRequest::default(),
            )
            .expect_err("generic fallback reports its callback transport failure");
        assert!(matches!(
            error,
            ContextError::Interpreter(InterpreterError::HostCallbackFailed)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn malformed_c_callback_completion_is_rejected_as_an_abi_error() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            46,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_invalid_completion,
            std::ptr::null_mut(),
        );
        // SAFETY: callback has static lifetime and user_data is null.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("valid generic descriptor")
        };
        let error = context
            .execute(
                "fn_host_call",
                &[Value::number(19.0)],
                ExecutionRequest::default(),
            )
            .expect_err("script completions are invalid as C host callback results");
        assert!(matches!(
            error,
            ContextError::Interpreter(InterpreterError::InvalidHostCompletion)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn abi_1_7_c_callback_cannot_return_the_abi_1_8_interrupted_completion() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let mut descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            0x7717,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_abi_1_7_interrupted_completion,
            std::ptr::null_mut(),
        );
        descriptor.abi_minor = 7;
        // SAFETY: callback has static lifetime and user_data is null.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("valid ABI 1.7 descriptor")
        };
        let error = context
            .execute(
                "fn_host_call",
                &[Value::number(19.0)],
                ExecutionRequest::default(),
            )
            .expect_err("ABI 1.7 must reject the ABI 1.8 interrupted completion tag");
        assert!(matches!(
            error,
            ContextError::Interpreter(InterpreterError::InvalidHostCompletion)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn canonical_handle_thunk_uses_the_same_scoped_runtime_handles() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_two_args_artifacts())
            .expect("verified two-argument OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            44,
            SIGNATURE_NUMBER_HANDLE_BINARY,
            SIGNATURE_ID_NUMBER_HANDLE_BINARY,
            None,
            Some(c_number_handle_add),
            c_generic_two_args_unexpected,
            std::ptr::null_mut(),
        );
        // SAFETY: static callbacks and null user_data satisfy the ABI contract.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("valid handle-signature descriptor")
        };
        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(19.0), Value::number(23.0)],
                ExecutionRequest::default(),
            )
            .expect("typed opaque-handle host call");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        context.unregister_host_function(slot).expect("unregister");
    }

    #[test]
    fn invalid_c_descriptor_signature_and_reserved_fields_are_rejected() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let context = runtime.create_context().expect("Context");
        let mut descriptor = c_host_descriptor(
            b"host.invalid",
            51,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_generic_echo,
            std::ptr::null_mut(),
        );
        descriptor.signature_id = SIGNATURE_ID_F64_BINARY;
        // SAFETY: the descriptor's callback and inline name remain valid.
        assert_eq!(
            unsafe { context.register_c_host_function(&descriptor) },
            Err(HostRegistrationError::InvalidDescriptor)
        );
        descriptor.signature_id = SIGNATURE_ID_GENERIC;
        descriptor.struct_size = descriptor.struct_size.saturating_sub(1);
        // SAFETY: descriptor callbacks and inline name remain valid.
        assert_eq!(
            unsafe { context.register_c_host_function(&descriptor) },
            Err(HostRegistrationError::InvalidDescriptor)
        );
        descriptor.struct_size = std::mem::size_of::<OgmaHostFunctionDescriptor>() as u32;
        descriptor.reserved_effects = 1;
        // SAFETY: the descriptor's callback and inline name remain valid.
        assert_eq!(
            unsafe { context.register_c_host_function(&descriptor) },
            Err(HostRegistrationError::InvalidDescriptor)
        );
        descriptor.reserved_effects = 0;
        descriptor.effects = EFFECT_MAY_REENTER;
        descriptor.abi_minor = 1;
        // ABI 1.1 did not define the re-entry effect bit; older descriptors
        // must not acquire ABI 1.2 semantics by setting a formerly reserved bit.
        // SAFETY: the descriptor's callback and inline name remain valid.
        assert_eq!(
            unsafe { context.register_c_host_function(&descriptor) },
            Err(HostRegistrationError::InvalidDescriptor)
        );
        descriptor.abi_minor = ABI_MINOR;
        // SAFETY: the descriptor's callback and inline name remain valid.
        let slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("ABI 1.2 descriptor may declare re-entry")
        };
        context
            .unregister_host_function(slot)
            .expect("unregister descriptor");
    }

    #[test]
    fn reentrant_host_callback_dispatches_static_capability_by_stable_identity() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("host-call module verifies");
        context.set_capabilities(0b01);
        context
            .register_host_function(
                HostFunctionDescriptor::new(0x7710, "native.host.echo")
                    .requiring_capabilities(0b01),
                |_call, arguments| {
                    let Some(value) = arguments.first().and_then(|value| value.as_number()) else {
                        return Err(HostError::CallbackFailed);
                    };
                    Ok(HostCallCompletion::Normal(Value::number(value + 11.0)))
                },
            )
            .expect("register capability selected by the native call-site identity");
        let selected_identity = Rc::new(Cell::new(stable_host_capability_identity(
            "native.host.echo",
        )));
        let callback_identity = Rc::clone(&selected_identity);
        context
            .register_host_function(
                HostFunctionDescriptor::new(0x7711, "benchmark.host.echo")
                    .with_effects(EFFECT_MAY_REENTER),
                move |call, arguments| {
                    call.call_host_capability(callback_identity.get(), arguments)
                },
            )
            .expect("register native-facing reentrant host callback");

        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("outer callback may invoke the statically linked host capability");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        assert_eq!(report.max_call_depth_reached, 1);

        // Capability authorization is evaluated by the canonical registry on
        // every nested invocation, not trusted from the native object's identity.
        context.set_capabilities(0);
        let denied = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("a capability denial is a JS Throw completion");
        assert!(matches!(denied.completion, ExecutionCompletion::Throw(_)));

        context.set_capabilities(0b01);
        selected_identity.set(0xfedc_ba98_7654_3210);
        let unknown = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect_err("unknown identities fail closed as host errors");
        assert!(matches!(
            unknown,
            ContextError::Interpreter(InterpreterError::HostCapabilityDenied(_))
        ));
    }

    #[test]
    fn abi_1_8_native_host_callback_dispatches_registered_capability() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("host-call module verifies");
        context.set_capabilities(0b01);
        let inner_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x7720, "native.host.echo")
                    .requiring_capabilities(0b01),
                |_call, arguments| {
                    let Some(value) = arguments.first().and_then(|value| value.as_number()) else {
                        return Err(HostError::CallbackFailed);
                    };
                    if value == 41.0 {
                        return Ok(HostCallCompletion::Interrupted(
                            ExecutionInterruption::Cancelled,
                        ));
                    }
                    Ok(HostCallCompletion::Normal(Value::number(value + 11.0)))
                },
            )
            .expect("register inner capability");

        let mut capture = CNativeReentrantCapture::default();
        let mut descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            0x7721,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_native_reentrant_host_call,
            std::ptr::addr_of_mut!(capture).cast::<c_void>(),
        );
        descriptor.abi_minor = 8;
        descriptor.effects =
            EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
        // SAFETY: the callback is static and capture remains live until unregistration.
        let outer_slot = unsafe {
            context
                .register_c_host_function(&descriptor)
                .expect("ABI 1.8 reentrant C callback registration")
        };

        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("C callback dispatches nested registered host capability via ABI 1.8");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        let nested = capture
            .completion
            .expect("C adapter records the ABI 1.8 nested completion");
        assert_eq!(nested.kind, EXECUTION_COMPLETION_RETURN);
        assert_eq!(nested.reserved, 0);
        assert!(matches!(context.root_snapshot().native_frames, 0));

        // ABI 1.8 transports nested cancellation through the unchanged C
        // OgmaCompletion layout, all the way back to the outer VM execution.
        let interrupted = context
            .execute(
                "fn_host_call",
                &[Value::number(41.0)],
                ExecutionRequest::default(),
            )
            .expect("nested C callback interruption remains an execution completion");
        assert!(matches!(
            interrupted.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        let nested = capture
            .completion
            .expect("C ABI captures the nested interrupted completion");
        assert_eq!(nested.kind, EXECUTION_COMPLETION_INTERRUPTED);
        assert_eq!(nested.interruption, EXECUTION_INTERRUPTION_CANCELLED);
        assert_eq!(nested.value, OgmaHandle::default());
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frame_roots, 0);
        assert!(context.native_frame_snapshots().is_empty());

        context
            .unregister_host_function(outer_slot)
            .expect("unregister outer C callback");
        context
            .unregister_host_function(inner_slot)
            .expect("unregister inner Rust capability");
    }

    #[test]
    fn registered_rust_host_callback_reenters_the_same_runtime_context() {
        let outer = host_call_artifacts();
        let nested_document: FunctionDocument = from_str(include_str!(
            "../../../tests/core-ir/fixtures/positive-ssa-branch.json"
        ))
        .expect("nested Core IR fixture");
        let nested = ogma_compiler::bytecode::compile_functions(&[nested_document])
            .expect("nested fixture compiles to OGMB")
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();
        let nested = ExecutableModule::load(nested).expect("nested module verifies");

        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context.load_module(outer).expect("outer module verifies");
        context
            .register_host_function(
                HostFunctionDescriptor::new(81, "benchmark.host.echo"),
                move |call, _arguments| {
                    call.collect().map_err(HostError::Runtime)?;
                    let mut no_host = NoHost;
                    match call
                        .execute_nested(
                            &nested,
                            "fn0",
                            &[Value::number(7.0), Value::number(7.0)],
                            &mut no_host,
                        )
                        .map_err(|_| HostError::Panicked)?
                    {
                        ExecutionCompletion::Return(value) => Ok(HostCallCompletion::Normal(value)),
                        ExecutionCompletion::Throw(value) => Ok(HostCallCompletion::Throw(value)),
                        ExecutionCompletion::Interrupted(reason) => {
                            Ok(HostCallCompletion::Interrupted(reason))
                        }
                    }
                },
            )
            .expect("register re-entrant host callback");

        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(31.0)],
                ExecutionRequest::default(),
            )
            .expect("nested execution reuses the active Runtime");
        assert_eq!(report.max_call_depth_reached, 2);
        assert!(report.max_stack_bytes_reached > 0);
        assert!(report.instructions_executed >= 4);
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(7.0)
        ));
    }

    #[test]
    fn cloned_host_registry_rejects_dispatch_on_a_different_runtime_heap() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut first_runtime = engine.create_runtime().expect("first Runtime");
        let mut first_context = first_runtime.create_context().expect("first Context");
        first_context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let descriptor = c_host_descriptor(
            b"benchmark.host.echo",
            47,
            SIGNATURE_GENERIC,
            SIGNATURE_ID_GENERIC,
            None,
            None,
            c_generic_echo,
            std::ptr::null_mut(),
        );
        // SAFETY: callback has static lifetime and user_data is null.
        unsafe {
            first_context
                .register_c_host_function(&descriptor)
                .expect("register callback in first Runtime");
        }
        let mut detached_registry = first_context.host_function_registry();
        drop(first_context);
        drop(first_runtime);

        let mut second_runtime = engine.create_runtime().expect("second Runtime");
        let mut second_context = second_runtime.create_context().expect("second Context");
        second_context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let module = second_context.module.as_ref().expect("loaded module");
        let error = module
            .execute(
                &mut second_context.runtime.heap,
                "fn_host_call",
                &[Value::number(31.0)],
                &mut detached_registry,
                ExecutionOptions::default(),
            )
            .expect_err("a cloned registry must not dispatch on another Runtime heap");
        assert!(matches!(error, InterpreterError::HostRuntimeMismatch));
    }

    #[test]
    fn host_registry_rejects_stale_slots_and_busy_unregistration() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let context = runtime.create_context().expect("Context");
        let registry = context.host_function_registry();
        let initial_version = registry.table_version();
        let descriptor = HostFunctionDescriptor::new(10, "host.test");
        let slot = registry
            .register(descriptor, |_call, _arguments| {
                Ok(HostCallCompletion::Normal(Value::undefined()))
            })
            .expect("registration");
        assert_eq!(registry.table_version(), initial_version + 1);
        registry.unregister(slot).expect("unregister");
        assert_eq!(registry.table_version(), initial_version + 2);
        assert_eq!(
            registry.unregister(slot),
            Err(HostRegistrationError::StaleSlot)
        );
    }

    #[test]
    fn registry_rejects_unregistration_while_a_callback_is_active() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        let registry = context.host_function_registry();
        let slot_cell = Rc::new(RefCell::new(None));
        let callback_result = Rc::new(RefCell::new(None));
        let callback_registry = registry.clone();
        let callback_slot = Rc::clone(&slot_cell);
        let callback_result_slot = Rc::clone(&callback_result);
        let slot = registry
            .register(
                HostFunctionDescriptor::new(90, "benchmark.host.echo"),
                move |_call, _arguments| {
                    let slot = callback_slot
                        .borrow()
                        .expect("published callback slot before execution");
                    *callback_result_slot.borrow_mut() = Some(
                        callback_registry
                            .unregister(slot)
                            .expect_err("active dispatch is busy"),
                    );
                    Ok(HostCallCompletion::Normal(Value::number(42.0)))
                },
            )
            .expect("register callback");
        *slot_cell.borrow_mut() = Some(slot);

        let report = context
            .execute(
                "fn_host_call",
                &[Value::number(1.0)],
                ExecutionRequest::default(),
            )
            .expect("active callback returns normally");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        assert_eq!(*callback_result.borrow(), Some(HostRegistrationError::Busy));
        registry
            .unregister(slot)
            .expect("unregister after dispatch");
    }

    #[test]
    fn engine_rejects_invalid_resource_configuration_before_runtime_creation() {
        assert!(EngineConfig::default().validate().is_ok());
        assert_eq!(EngineConfig::default().max_loaded_modules, 256);
        assert_eq!(EngineConfig::default().max_pending_jobs, 1024);
        assert_eq!(EngineConfig::default().max_jobs_per_pump, 64);
        let invalid_heap = EngineConfig {
            heap_quota_bytes: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_heap),
            Err(ConfigurationError::ZeroHeapQuota)
        ));
        let invalid_fuel = EngineConfig {
            instruction_budget: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_fuel),
            Err(ConfigurationError::ZeroInstructionBudget)
        ));
        let invalid_poll = EngineConfig {
            interrupt_poll_interval: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_poll),
            Err(ConfigurationError::ZeroPollInterval)
        ));
        let invalid_module_limit = EngineConfig {
            max_loaded_modules: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_module_limit),
            Err(ConfigurationError::ZeroLoadedModuleLimit)
        ));
        let oversized_module_limit = EngineConfig {
            max_loaded_modules: 4097,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(oversized_module_limit),
            Err(ConfigurationError::LoadedModuleLimitTooLarge)
        ));
        let invalid_jobs = EngineConfig {
            max_pending_jobs: 1_048_577,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_jobs),
            Err(ConfigurationError::PendingJobLimitTooLarge)
        ));
        let invalid_job_budget = EngineConfig {
            max_jobs_per_pump: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_job_budget),
            Err(ConfigurationError::InvalidJobPumpBudget)
        ));
        let oversized_job_budget = EngineConfig {
            max_jobs_per_pump: 1_048_577,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(oversized_job_budget),
            Err(ConfigurationError::InvalidJobPumpBudget)
        ));
        let invalid = EngineConfig {
            max_call_depth: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid),
            Err(ConfigurationError::ZeroCallDepth)
        ));
        let invalid_stack = EngineConfig {
            max_stack_bytes: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid_stack),
            Err(ConfigurationError::ZeroStackQuota)
        ));
        let invalid = EngineConfig {
            max_allocation_bytes: 2 * 1024 * 1024,
            heap_quota_bytes: 1024 * 1024,
            ..EngineConfig::default()
        };
        assert!(matches!(
            Engine::new(invalid),
            Err(ConfigurationError::InvalidAllocationLimit)
        ));
    }

    #[test]
    fn rust_host_callback_uses_opaque_roots_across_forced_collection() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        context
            .register_host_function(
                HostFunctionDescriptor::new(78, "benchmark.host.echo"),
                |call, _arguments| {
                    let value = call
                        .create_string("callback root survives GC")
                        .map_err(HostError::Runtime)?;
                    let root = call.retain_value(value).map_err(HostError::Runtime)?;
                    call.collect().map_err(HostError::Runtime)?;
                    let rooted = call.resolve_root(root).map_err(HostError::Runtime)?;
                    call.release_root(root).map_err(HostError::Runtime)?;
                    Ok(HostCallCompletion::Normal(rooted))
                },
            )
            .expect("register Rust callback");

        let report = context
            .execute_persistent(
                "fn_host_call",
                &[Value::number(1.0)],
                ExecutionRequest::default(),
            )
            .expect("host callback roots its result during GC");
        let PersistentCompletion::Return(handle) = report.completion else {
            panic!("expected callback string Return");
        };
        let value = context.resolve(handle).expect("persistent callback result");
        let units = context
            .read_string_utf16(value)
            .expect("callback string survived collection");
        assert_eq!(
            String::from_utf16(&units).expect("valid callback string"),
            "callback root survives GC"
        );
        context.release(handle).expect("release result root");
    }

    #[test]
    fn rust_host_callback_reenters_a_foreign_module_function_with_shared_receiver_and_budget() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context
            .load_module(compile_source(
                "function maker() { const offset = 7; return function(x) { return this.base + x + offset; }; } function throwingMaker() { return function(x) { throw this.base + x; }; }",
            ))
            .expect("closure module verifies");
        let maker = context
            .functions()
            .expect("closure function metadata")
            .into_iter()
            .find(|function| function.name == "maker")
            .expect("maker function")
            .id;
        let maker_functions = context.functions().expect("maker metadata");
        let throwing_maker = maker_functions
            .iter()
            .find(|function| function.name == "throwingMaker")
            .expect("throwing maker function")
            .id
            .clone();
        let target = match context
            .execute(&maker, &[], ExecutionRequest::default())
            .expect("maker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => {
                context.persist_function(value).expect("persist closure")
            }
            completion => panic!("expected closure, got {completion:?}"),
        };
        let throwing_target = match context
            .execute(&throwing_maker, &[], ExecutionRequest::default())
            .expect("throwing maker executes")
            .completion
        {
            ExecutionCompletion::Return(value) => context
                .persist_function(value)
                .expect("persist throwing closure"),
            completion => panic!("expected throwing closure, got {completion:?}"),
        };

        context
            .load_module(compile_source(
                "function caller(target) { const receiver = { base: 35 }; return globalThis.rustBridge(target, receiver, 5); } function throwingCaller(target) { const receiver = { base: 35 }; return globalThis.rustBridge(target, receiver, 5); }",
            ))
            .expect("caller module verifies");
        let caller_functions = context.functions().expect("caller metadata");
        let caller = caller_functions
            .iter()
            .find(|function| function.name == "caller")
            .expect("caller function")
            .id
            .clone();
        let throwing_caller = caller_functions
            .iter()
            .find(|function| function.name == "throwingCaller")
            .expect("throwingCaller function")
            .id
            .clone();
        let global = context.global_this().expect("globalThis");

        let callback = |call: &mut HostCallContext<'_>, arguments: &[Value]| {
            let callee = *arguments.first().ok_or(HostError::CallbackFailed)?;
            let this_value = *arguments.get(1).ok_or(HostError::CallbackFailed)?;
            let argument = *arguments.get(2).ok_or(HostError::CallbackFailed)?;
            let nested = call
                .call_function(callee, this_value, &[argument])
                .map_err(|_| HostError::CallbackFailed)?;
            match nested {
                ExecutionCompletion::Return(value) => Ok(HostCallCompletion::Normal(value)),
                ExecutionCompletion::Throw(value) => Ok(HostCallCompletion::Throw(value)),
                ExecutionCompletion::Interrupted(reason) => {
                    Ok(HostCallCompletion::Interrupted(reason))
                }
            }
        };

        let denied_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6610, "native.rust.reenter"),
                callback,
            )
            .expect("register Rust callback without re-entry effect");
        let denied_bridge = context
            .create_host_function(denied_slot)
            .expect("create denied bridge");
        let denied_value = context
            .resolve(denied_bridge)
            .expect("resolve denied bridge");
        context
            .define_own_data_property(global, "rustBridge", denied_value)
            .expect("install denied bridge");
        let denied = context.execute(
            &caller,
            &[context.resolve_function(target).expect("resolve target")],
            ExecutionRequest::default(),
        );
        assert!(
            matches!(
                denied,
                Err(ContextError::Interpreter(
                    InterpreterError::HostCallbackFailed
                ))
            ),
            "Rust callbacks must not re-enter unless EFFECT_MAY_REENTER is declared: {denied:?}"
        );
        context
            .unregister_host_function(denied_slot)
            .expect("unregister denied callback");
        context
            .release(denied_bridge)
            .expect("release denied bridge root");

        let slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6611, "native.rust.reenter").with_effects(
                    EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER,
                ),
                callback,
            )
            .expect("register reentrant Rust callback");
        let bridge = context
            .create_host_function(slot)
            .expect("create Rust bridge");
        let bridge_value = context.resolve(bridge).expect("resolve Rust bridge");
        context
            .define_own_data_property(global, "rustBridge", bridge_value)
            .expect("install Rust bridge");

        let report = context
            .execute(
                &caller,
                &[context.resolve_function(target).expect("resolve target")],
                ExecutionRequest::default(),
            )
            .expect("Rust callback re-enters the foreign closure module");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(47.0)
        ));
        assert_eq!(
            report
                .stack_trace
                .iter()
                .map(|frame| frame.kind)
                .collect::<Vec<_>>(),
            Vec::<ExecutionFrameKind>::new()
        );

        let throwing_target_value = context
            .resolve_function(throwing_target)
            .expect("resolve throwing closure");
        let thrown = context
            .execute(
                &throwing_caller,
                &[throwing_target_value],
                ExecutionRequest::default(),
            )
            .expect("Rust callback preserves the nested Throw completion");
        assert!(matches!(
            thrown.completion,
            ExecutionCompletion::Throw(value) if value.as_number() == Some(40.0)
        ));
        assert_eq!(
            thrown
                .stack_trace
                .iter()
                .map(|frame| frame.kind)
                .collect::<Vec<_>>(),
            vec![
                ExecutionFrameKind::Interpreter,
                ExecutionFrameKind::HostCallback,
                ExecutionFrameKind::Interpreter,
            ]
        );
        assert_eq!(thrown.stack_trace[1].function_id, "host:26129");
        assert_eq!(thrown.stack_trace[1].function_name, "native.rust.reenter");
        assert!(
            thrown
                .stack_trace
                .last()
                .is_some_and(|frame| frame.closure_context.is_some())
        );

        context
            .unregister_host_function(slot)
            .expect("unregister Rust callback");
        context.release(bridge).expect("release Rust bridge root");
        context
            .release_function(target)
            .expect("release closure root");
        context
            .release_function(throwing_target)
            .expect("release throwing closure root");
    }

    #[test]
    fn rust_reentrant_call_observes_cancellation_after_nested_host_callback() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function caller() { return globalThis.cancelBridge(); }",
            ))
            .expect("cancellation fixture verifies");
        let caller = context
            .functions()
            .expect("fixture functions")
            .into_iter()
            .find(|function| function.name == "caller")
            .expect("caller")
            .id;
        let global = context.global_this().expect("globalThis");
        let cancellation = CancellationToken::new();
        let callback_cancellation = cancellation.clone();
        let inner_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6613, "native.rust.cancel-inner"),
                move |_call, _arguments| {
                    callback_cancellation.cancel();
                    Ok(HostCallCompletion::Normal(Value::number(42.0)))
                },
            )
            .expect("register nested callback that cancels the parent execution");
        let inner_bridge = context
            .create_host_function(inner_slot)
            .expect("create nested cancellation callback");
        let inner_value = context
            .resolve(inner_bridge)
            .expect("resolve nested cancellation callback");
        let outer_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6612, "native.rust.cancel-outer")
                    .with_effects(EFFECT_MAY_REENTER),
                move |call, _arguments| {
                    let nested = call
                        .call_function(inner_value, Value::undefined(), &[])
                        .map_err(|_| HostError::CallbackFailed)?;
                    match nested {
                        ExecutionCompletion::Return(value) => Ok(HostCallCompletion::Normal(value)),
                        ExecutionCompletion::Throw(value) => Ok(HostCallCompletion::Throw(value)),
                        ExecutionCompletion::Interrupted(reason) => {
                            Ok(HostCallCompletion::Interrupted(reason))
                        }
                    }
                },
            )
            .expect("register reentrant outer callback");
        let outer_bridge = context
            .create_host_function(outer_slot)
            .expect("create outer cancellation bridge");
        let outer_value = context
            .resolve(outer_bridge)
            .expect("resolve outer cancellation bridge");
        context
            .define_own_data_property(global, "cancelBridge", outer_value)
            .expect("install outer cancellation bridge");
        let report = context
            .execute(
                &caller,
                &[],
                ExecutionRequest {
                    cancellation: Some(cancellation),
                    ..ExecutionRequest::default()
                },
            )
            .expect("nested callback cancellation is an execution completion");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        assert!(
            report.instructions_executed > 0,
            "the parent executes the call site before the nested callback cancels it"
        );
        context
            .unregister_host_function(outer_slot)
            .expect("unregister outer callback");
        context
            .unregister_host_function(inner_slot)
            .expect("unregister inner callback");
        context.release(outer_bridge).expect("release outer bridge");
        context.release(inner_bridge).expect("release inner bridge");
    }

    #[test]
    fn reentrant_registered_host_completion_observes_cancellation_after_nested_callback() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function caller() { return globalThis.outerBridge(); }",
            ))
            .expect("caller module verifies");
        let caller = context
            .functions()
            .expect("caller metadata")
            .into_iter()
            .find(|function| function.name == "caller")
            .expect("caller function")
            .id;
        let global = context.global_this().expect("globalThis");
        let cancellation = CancellationToken::new();
        let inner_cancellation = cancellation.clone();
        let inner_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6613, "native.rust.inner-cancel"),
                move |_call, _arguments| {
                    inner_cancellation.cancel();
                    Ok(HostCallCompletion::Normal(Value::number(17.0)))
                },
            )
            .expect("register nested host callback");
        let inner_bridge = context
            .create_host_function(inner_slot)
            .expect("create nested host Function");
        let inner_value = context
            .resolve(inner_bridge)
            .expect("resolve nested Function");
        let outer_slot = context
            .register_host_function(
                HostFunctionDescriptor::new(0x6614, "native.rust.outer")
                    .with_effects(EFFECT_MAY_REENTER),
                move |call, _arguments| match call
                    .call_function(inner_value, Value::undefined(), &[])
                    .map_err(|_| HostError::CallbackFailed)?
                {
                    ExecutionCompletion::Return(value) => Ok(HostCallCompletion::Normal(value)),
                    ExecutionCompletion::Throw(value) => Ok(HostCallCompletion::Throw(value)),
                    ExecutionCompletion::Interrupted(reason) => {
                        Ok(HostCallCompletion::Interrupted(reason))
                    }
                },
            )
            .expect("register reentrant host callback");
        let outer_bridge = context
            .create_host_function(outer_slot)
            .expect("create outer host Function");
        let outer_value = context
            .resolve(outer_bridge)
            .expect("resolve outer Function");
        context
            .define_own_data_property(global, "outerBridge", outer_value)
            .expect("install outer host Function");

        let report = context
            .execute(
                &caller,
                &[],
                ExecutionRequest {
                    cancellation: Some(cancellation),
                    ..ExecutionRequest::default()
                },
            )
            .expect("cancellation is an execution completion, not transport failure");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        assert!(report.instructions_executed > 0);

        context
            .unregister_host_function(outer_slot)
            .expect("unregister outer callback");
        context
            .unregister_host_function(inner_slot)
            .expect("unregister inner callback");
        context.release(outer_bridge).expect("release outer bridge");
        context.release(inner_bridge).expect("release inner bridge");
    }

    #[test]
    fn temporary_root_scope_keeps_values_alive_during_collection_then_releases_them() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let value = context.create_string("scoped value").expect("String");
        let mut scope = context.open_root_scope().expect("root scope");
        scope.root(value).expect("root the value");
        scope.collect().expect("collect while scoped");
        scope.close().expect("close root scope");

        let text = context
            .read_string_utf16(value)
            .expect("value survived the scoped collection");
        assert_eq!(
            String::from_utf16(&text).expect("valid text"),
            "scoped value"
        );
        context.collect().expect("collect after scope closure");
        assert!(context.read_string_utf16(value).is_err());
    }

    #[test]
    fn host_throw_completion_is_persisted_as_a_distinct_script_completion() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(host_call_artifacts())
            .expect("verified OGMB");
        context
            .register_host_function(
                HostFunctionDescriptor::new(77, "benchmark.host.echo"),
                |_call, _arguments| Ok(HostCallCompletion::Throw(Value::number(99.0))),
            )
            .expect("register throwing callback");

        let report = context
            .execute_persistent(
                "fn_host_call",
                &[Value::number(1.0)],
                ExecutionRequest::default(),
            )
            .expect("throw is a normal interpreter completion");
        let PersistentCompletion::Throw(handle) = report.completion else {
            panic!("host Throw must remain distinct from Return");
        };
        assert_eq!(
            context
                .resolve(handle)
                .expect("persistent throw value")
                .as_number(),
            Some(99.0)
        );
        context.collect().expect("throw value survives forced GC");
        assert_eq!(
            context
                .resolve(handle)
                .expect("persistent throw after GC")
                .as_number(),
            Some(99.0)
        );
        context
            .release(handle)
            .expect("release persistent thrown value");
    }

    #[test]
    fn c_callback_helpers_reject_wrong_thread_access_before_touching_the_heap() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let context = runtime.create_context().expect("Context");
        let runtime_ptr = Rc::as_ptr(&context.runtime.abi_runtime) as usize;
        let context_handle = context.host_functions.context_handle;
        let result = std::thread::spawn(move || {
            let mut number = 0.0;
            // SAFETY: pointer is kept alive by the joining parent thread; the
            // C helper rejects the non-owner thread before accessing Runtime cells.
            unsafe {
                ogma_context_get_number(
                    runtime_ptr as *const OgmaRuntime,
                    context_handle,
                    OgmaHandle::default(),
                    &mut number,
                )
            }
        })
        .join()
        .expect("wrong-thread helper call completes");
        assert_eq!(result, OgmaStatus::WRONG_THREAD);
    }

    #[test]
    fn this_expression_returns_the_member_call_receiver() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function invoke(receiver) { receiver.readThis = function() { return this; }; return receiver.readThis(); } function sameValue(left, right) { return left === right; }",
            ))
            .expect("source with a member call and this compiles");
        let functions = context.functions().expect("function metadata");
        let invoke = functions
            .iter()
            .find(|function| function.name == "invoke")
            .expect("invoke function");
        let same_value = functions
            .iter()
            .find(|function| function.name == "sameValue")
            .expect("sameValue function");
        let receiver = context.create_object().expect("receiver object");
        let expected_receiver = context.persist(receiver).expect("root receiver");
        let report = context
            .execute_persistent(&invoke.id, &[receiver], ExecutionRequest::default())
            .expect("method returns its actual receiver");
        let PersistentCompletion::Return(result) = report.completion else {
            panic!("expected returned receiver");
        };
        let actual_receiver = context.resolve(result).expect("persistent receiver");
        let equality = context
            .execute_persistent(
                &same_value.id,
                &[actual_receiver, receiver],
                ExecutionRequest::default(),
            )
            .expect("strict equality compares the returned receiver");
        let PersistentCompletion::Return(is_same) = equality.completion else {
            panic!("expected strict equality result");
        };
        assert_eq!(
            context
                .resolve(is_same)
                .expect("persistent equality result")
                .as_boolean(),
            Some(true),
            "object.method() must pass the object as this, including for strict functions"
        );
        context.release(is_same).expect("release equality result");
        context
            .release(expected_receiver)
            .expect("release expected receiver root");
        context.release(result).expect("release returned receiver");
    }

    #[test]
    fn class_default_constructor_initializes_fields_and_installs_prototype_methods() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { class Counter { value = 4; getValue() { return this.value; } } const counter = new Counter(); return counter.getValue(); }",
            ))
            .expect("class declaration and default constructor compile to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("class construction and instance method call execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected instance method result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent method result")
                .as_number(),
            Some(4.0),
            "default construction must initialize instance fields and bind prototype methods"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn object_array_spread_and_template_literals_execute_end_to_end() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { const base = { x: 2, y: 3 }; const config = { ...base, z: 4 }; const values = [config.x, config.y, config.z]; return `${values[0]}:${values[1]}:${values[2]}`; }",
            ))
            .expect("object/array/spread/template source compiles to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("object/array/spread/template source executes");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected template string");
        };
        let units = context
            .read_string_utf16(context.resolve(value).expect("persistent string"))
            .expect("template result is a String");
        assert_eq!(
            String::from_utf16(&units).expect("valid template text"),
            "2:3:4"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn logical_and_conditional_expressions_short_circuit_with_value_preservation() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { let touched = 0; const andValue = false && (touched = 1); const orValue = true || (touched = 2); const nullish = null ?? (touched = 4); const zero = 0 ?? (touched = 8); const selected = true ? 3 : (touched = 16); return touched + nullish + zero + selected; }",
            ))
            .expect("logical and conditional expressions compile to verified OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("short-circuit expressions execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected numeric result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent numeric result")
                .as_number(),
            Some(11.0),
            "&& and || must skip the right side; ?? must only evaluate its right side for nullish values; ?: must evaluate only the selected branch"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn global_this_is_a_runtime_managed_persistent_object() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { globalThis.game = { score: 42 }; return globalThis.game.score; }",
            ))
            .expect("globalThis access compiles to verified OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("globalThis property access executes");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected global property result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent score")
                .as_number(),
            Some(42.0)
        );
        context.release(value).expect("release score");
    }

    #[test]
    fn nested_for_headers_continue_and_break_execute_with_correct_targets() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { let total = 0; for (let outer = 0; outer < 2; outer = outer + 1) { for (let index = 0; index < 4; index = index + 1) { if (index === 1) continue; if (index === 3) break; total = total + 1; } } return total; }",
            ))
            .expect("nested for headers and loop-control statements compile to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("nested for/continue/break execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected loop result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent loop result")
                .as_number(),
            Some(4.0),
            "continue must execute the for update before retesting; break must skip the update and exit only the inner loop"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn multiplication_and_compound_addition_execute_end_to_end() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { let total = 0; total += (2 * 3); const state = { score: 1 }; state.score += 4; return total + state.score; }",
            ))
            .expect("multiply and += compile to verified OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("multiply and += execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected numeric result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent numeric result")
                .as_number(),
            Some(11.0)
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn for_of_iterates_a_dense_array_with_const_bindings_and_continue() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { let total = 0; for (const value of [1, 2, 3, 4]) { if (value === 2) continue; total += value; } return total; }",
            ))
            .expect("for-of array source compiles to verified OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("for-of array loop executes");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected numeric loop result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent loop result")
                .as_number(),
            Some(8.0)
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn set_builtin_supports_dedup_membership_mutation_and_for_of() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { const values = new Set(); values.add(2); values.add(3); values.add(2); const before = values.size; const has = values.has(3); let total = 0; for (const value of values) { total += value; } const deleted = values.delete(2); const after = values.size; values.clear(); return total + before + (has ? 1 : 0) + (deleted ? 1 : 0) + after + values.size; }",
            ))
            .expect("Set constructor, prototype methods and for-of compile to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("Set methods and iteration execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected Set aggregate result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent Set result")
                .as_number(),
            Some(10.0),
            "Set must preserve insertion order, deduplicate with SameValueZero, update size, and expose a stable for-of snapshot"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn number_and_math_builtins_coerce_and_select_numeric_extrema() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { return Math.max(0, Number(true) * 5) + Math.min(4, Number(false) + 3); }",
            ))
            .expect("Number/Math globals compile to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("Number/Math builtins execute");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected numeric builtin result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent Number result")
                .as_number(),
            Some(8.0)
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn non_captured_const_bindings_in_loop_blocks_reinitialize_per_iteration() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { let total = 0; for (let index = 0; index < 4; index = index + 1) { const current = index + 1; total += current; } return total; }",
            ))
            .expect("loop-local non-captured const compiles");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("loop-local const reinitializes");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected numeric loop result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent loop result")
                .as_number(),
            Some(10.0),
            "SSA value for a non-captured const must be refreshed on each loop iteration"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn new_expression_constructs_an_instance_and_runs_the_constructor() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function run() { function Box(value) { this.value = value; } const box = new Box(42); return box.value; }",
            ))
            .expect("constructor invocation compiles to OGMB");
        let run = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "run")
            .expect("run function");
        let report = context
            .execute_persistent(&run.id, &[], ExecutionRequest::default())
            .expect("new expression executes");
        let PersistentCompletion::Return(value) = report.completion else {
            panic!("expected constructor result");
        };
        assert_eq!(
            context
                .resolve(value)
                .expect("persistent result")
                .as_number(),
            Some(42.0),
            "new must create an object and invoke the constructor with that object as this"
        );
        context.release(value).expect("release result");
    }

    #[test]
    fn long_set_builtin_scans_share_the_execution_budget() {
        let engine = Engine::new(EngineConfig {
            interrupt_poll_interval: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function build() { const values = new Set(); for (let i = 0; i < 128; i = i + 1) values.add(i); return values; } function scan(values) { return values.has(-1); }",
            ))
            .expect("Set source compiles to verified OGMB");
        let functions = context.functions().expect("function metadata");
        let build_id = functions
            .iter()
            .find(|function| function.name == "build")
            .expect("build function")
            .id
            .clone();
        let scan_id = functions
            .iter()
            .find(|function| function.name == "scan")
            .expect("scan function")
            .id
            .clone();

        let build = context
            .execute_persistent(&build_id, &[], ExecutionRequest::default())
            .expect("build Set");
        let PersistentCompletion::Return(values_handle) = build.completion else {
            panic!("expected persistent Set");
        };
        let values = context.resolve(values_handle).expect("live Set value");

        let report = context
            .execute(
                &scan_id,
                &[values],
                ExecutionRequest {
                    instruction_budget: Some(32),
                    ..ExecutionRequest::default()
                },
            )
            .expect("Set.has reports cooperative fuel interruption");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
        ));
        assert!(
            (32..=33).contains(&report.instructions_executed),
            "Set.has must charge its internal scan to the same bounded execution budget, got {}",
            report.instructions_executed
        );
        context
            .release(values_handle)
            .expect("release persistent Set");
    }

    #[test]
    fn interrupted_set_mutations_do_not_publish_partial_changes() {
        let engine = Engine::new(EngineConfig {
            interrupt_poll_interval: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function build() { const values = new Set(); for (let i = 0; i < 128; i = i + 1) values.add(i); return values; } function addValue(values) { return values.add(1000); } function deleteValue(values) { return values.delete(64); } function getSize(values) { return values.size; } function hasValue(values, value) { return values.has(value); }",
            ))
            .expect("Set mutation source compiles to verified OGMB");
        let functions = context.functions().expect("function metadata");
        let function_id = |name: &str| {
            functions
                .iter()
                .find(|function| function.name == name)
                .unwrap_or_else(|| panic!("missing {name} function"))
                .id
                .clone()
        };
        let build_id = function_id("build");
        let add_id = function_id("addValue");
        let delete_id = function_id("deleteValue");
        let size_id = function_id("getSize");
        let has_id = function_id("hasValue");

        let build = context
            .execute_persistent(&build_id, &[], ExecutionRequest::default())
            .expect("build Set");
        let PersistentCompletion::Return(values_handle) = build.completion else {
            panic!("expected persistent Set");
        };
        let values = context.resolve(values_handle).expect("live Set value");

        for operation in [(&add_id, "Set.add"), (&delete_id, "Set.delete")] {
            let report = context
                .execute(
                    operation.0,
                    &[values],
                    ExecutionRequest {
                        instruction_budget: Some(32),
                        ..ExecutionRequest::default()
                    },
                )
                .expect("Set mutation reports cooperative fuel interruption");
            assert!(
                matches!(
                    report.completion,
                    ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
                ),
                "{} ignored its shared execution budget: {:?}",
                operation.1,
                report.completion
            );

            let size = context
                .execute(&size_id, &[values], ExecutionRequest::default())
                .expect("read Set size after interruption");
            assert!(
                matches!(size.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(128.0)),
                "{} published a partially-completed replacement: {:?}",
                operation.1,
                size.completion
            );
        }

        let contains_original = context
            .execute(
                &has_id,
                &[values, Value::number(64.0)],
                ExecutionRequest::default(),
            )
            .expect("read original Set element after interrupted deletion");
        assert!(matches!(
            contains_original.completion,
            ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
        ));
        let contains_uncommitted_addition = context
            .execute(
                &has_id,
                &[values, Value::number(1000.0)],
                ExecutionRequest::default(),
            )
            .expect("read absent Set element after interrupted addition");
        assert!(matches!(
            contains_uncommitted_addition.completion,
            ExecutionCompletion::Return(value) if value.as_boolean() == Some(false)
        ));

        context
            .release(values_handle)
            .expect("release persistent Set");
    }

    #[test]
    fn math_min_max_argument_scans_share_the_execution_budget() {
        let engine = Engine::new(EngineConfig {
            interrupt_poll_interval: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let arguments = (0..128)
            .rev()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(",");
        context
            .load_module(compile_source(&format!(
                "function scanMin() {{ return Math.min({arguments}); }} function scanMax() {{ return Math.max({arguments}); }}"
            )))
            .expect("Math source compiles to verified OGMB");
        let functions = context.functions().expect("function metadata");

        for function_name in ["scanMin", "scanMax"] {
            let function_id = functions
                .iter()
                .find(|function| function.name == function_name)
                .unwrap_or_else(|| panic!("missing {function_name} function"))
                .id
                .clone();
            let report = context
                .execute(
                    &function_id,
                    &[],
                    ExecutionRequest {
                        instruction_budget: Some(32),
                        ..ExecutionRequest::default()
                    },
                )
                .unwrap_or_else(|error| {
                    panic!("{function_name} should interrupt cooperatively: {error:?}")
                });
            assert!(
                matches!(
                    report.completion,
                    ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
                ),
                "{function_name} ignored its shared execution budget: {:?}",
                report.completion
            );
            assert!(
                (32..=33).contains(&report.instructions_executed),
                "{function_name} exceeded its one-unit poll window: {}",
                report.instructions_executed
            );
        }
    }

    #[test]
    fn execution_request_enforces_cancellation_and_deadline_at_entry() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source("function identity(value) { return value; }"))
            .expect("verified compiled source");
        let identity_id = context
            .functions()
            .expect("verified function metadata")
            .into_iter()
            .find(|function| function.name == "identity")
            .expect("compiled identity function")
            .id;

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let cancelled = context
            .execute(
                &identity_id,
                &[Value::number(42.0)],
                ExecutionRequest {
                    cancellation: Some(cancellation),
                    ..ExecutionRequest::default()
                },
            )
            .expect("cancellation is an execution completion");
        assert!(matches!(
            cancelled.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        assert_eq!(cancelled.instructions_executed, 0);

        let deadline = context
            .execute(
                &identity_id,
                &[Value::number(42.0)],
                ExecutionRequest {
                    time_budget: Some(Duration::ZERO),
                    ..ExecutionRequest::default()
                },
            )
            .expect("expired deadline is an execution completion");
        assert!(matches!(
            deadline.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::DeadlineExceeded)
        ));
        assert_eq!(deadline.instructions_executed, 0);
    }

    #[test]
    fn execution_request_rejects_zero_per_call_stack_fuel_and_depth_limits() {
        let engine = Engine::new(EngineConfig::default()).expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source("function identity(value) { return value; }"))
            .expect("verified compiled source");
        let identity_id = context
            .functions()
            .expect("verified function metadata")
            .into_iter()
            .find(|function| function.name == "identity")
            .expect("compiled identity function")
            .id;

        for request in [
            ExecutionRequest {
                max_stack_bytes: Some(0),
                ..ExecutionRequest::default()
            },
            ExecutionRequest {
                instruction_budget: Some(0),
                ..ExecutionRequest::default()
            },
            ExecutionRequest {
                max_call_depth: Some(0),
                ..ExecutionRequest::default()
            },
        ] {
            assert!(matches!(
                context.execute(&identity_id, &[Value::number(1.0)], request),
                Err(ContextError::Configuration(_))
            ));
        }
    }

    #[test]
    fn independent_runtimes_have_independent_heap_identity_and_roots() {
        let engine = Engine::new(EngineConfig::default()).expect("valid config");
        let mut first = engine.create_runtime().expect("first Runtime");
        let mut second = engine.create_runtime().expect("second Runtime");
        assert_ne!(first.id(), second.id());
        let mut first_context = first.create_context().expect("first Context");
        let second_context = second.create_context().expect("second Context");
        let value = first_context
            .create_string("first")
            .expect("String allocation");
        let handle = first_context.persist(value).expect("persistent root");
        assert!(second_context.resolve(handle).is_err());
        first_context.release(handle).expect("release");
    }

    #[test]
    fn native_f64_entries_dispatch_through_the_shared_runtime_and_leave_no_frames() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "'use strict'; function run(value) { function nativeAdd(input) { return input + 1; } return nativeAdd(value); }",
            ))
            .expect("source compiles to OGMB");

        let functions = context.functions().expect("function metadata");
        let native_id = functions
            .iter()
            .find(|function| function.name == "nativeAdd")
            .expect("nativeAdd function")
            .id
            .clone();
        let run_id = functions
            .iter()
            .find(|function| function.name == "run")
            .expect("run function")
            .id
            .clone();

        context
            .register_native_f64_function(
                NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 1, 3),
                |arguments| arguments[0] + 1.0,
            )
            .expect("register linked F64 entry");

        let report = context
            .execute(&run_id, &[Value::number(41.0)], ExecutionRequest::default())
            .expect("native function call executes");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frames, 0);
    }

    #[test]
    fn native_f64_debug_polling_enters_at_the_declared_nonzero_safepoint() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "'use strict'; function run(value) { function nativeAdd(input) { return input + 1; } return nativeAdd(value); }",
            ))
            .expect("source compiles to OGMB");
        let functions = context.functions().expect("function metadata");
        let native_id = functions
            .iter()
            .find(|function| function.name == "nativeAdd")
            .expect("nativeAdd function")
            .id
            .clone();
        let run_id = functions
            .iter()
            .find(|function| function.name == "run")
            .expect("run function")
            .id
            .clone();
        context
            .register_native_f64_debug_polling_function(
                NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 1, 1)
                    .with_safepoint_ids(7, vec![7, 9]),
                |native, arguments| {
                    // Exercise exactly the callback contract used by generated v2
                    // native objects: a nonzero entry map followed by a return map.
                    // SAFETY: the opaque pointer is used only with this poll callback
                    // during the current synchronous native entry.
                    let user_data = unsafe { native.as_opaque_ptr() };
                    let poll = NativeF64ExecutionContext::debug_poll_callback();
                    let entry_status = unsafe { poll(user_data, 7, 0, 1) };
                    if entry_status != NATIVE_F64_ENTRY_RETURNED {
                        return Err(HostError::CallbackFailed);
                    }
                    let return_status = unsafe { poll(user_data, 9, 1, 0) };
                    native.finish_entry(return_status, arguments[0] + 1.0)
                },
            )
            .expect("register nonzero entry/return map IDs");

        let report = context
            .execute(&run_id, &[Value::number(41.0)], ExecutionRequest::default())
            .expect("native frame enters using its declared entry safepoint ID 7");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ));
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert_eq!(context.root_snapshot().native_frame_roots, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }

    #[test]
    fn native_f64_argument_guard_falls_back_to_the_original_ogmb_body() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "'use strict'; function run(value) { function nativeAdd(input) { return input + 1; } return nativeAdd(value); }",
            ))
            .expect("source compiles to OGMB");

        let functions = context.functions().expect("function metadata");
        let native_id = functions
            .iter()
            .find(|function| function.name == "nativeAdd")
            .expect("nativeAdd function")
            .id
            .clone();
        let run_id = functions
            .iter()
            .find(|function| function.name == "run")
            .expect("run function")
            .id
            .clone();
        let native_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let observed_calls = std::sync::Arc::clone(&native_calls);

        context
            .register_native_f64_function(
                NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 1, 3),
                move |arguments| {
                    observed_calls.fetch_add(1, Ordering::Relaxed);
                    arguments[0] + 1.0
                },
            )
            .expect("register guarded F64 entry");

        let report = context
            .execute(
                &run_id,
                &[Value::boolean(true)],
                ExecutionRequest::default(),
            )
            .expect("non-number input falls back to OGMB");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(2.0)
        ));
        assert_eq!(native_calls.load(Ordering::Relaxed), 0);
        assert_eq!(context.root_snapshot().native_frames, 0);
    }

    #[test]
    fn native_f64_work_is_charged_to_the_shared_execution_budget() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "'use strict'; function run(value) { function nativeAdd(input) { return input + 1; } return nativeAdd(value); }",
            ))
            .expect("source compiles to OGMB");

        let functions = context.functions().expect("function metadata");
        let native_id = functions
            .iter()
            .find(|function| function.name == "nativeAdd")
            .expect("nativeAdd function")
            .id
            .clone();
        let run_id = functions
            .iter()
            .find(|function| function.name == "run")
            .expect("run function")
            .id
            .clone();
        context
            .register_native_f64_function(
                NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 1, 3),
                |arguments| arguments[0] + 1.0,
            )
            .expect("register linked F64 entry");

        let report = context
            .execute(
                &run_id,
                &[Value::number(41.0)],
                ExecutionRequest {
                    instruction_budget: Some(2),
                    ..ExecutionRequest::default()
                },
            )
            .expect("native work produces a cooperative interruption");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
        ));
        assert_eq!(context.root_snapshot().native_frames, 0);
    }
}
