//! Portable OGMB v1 register-bytecode interpreter.
//!
//! The interpreter verifies serialized artifacts before dispatch and delegates
//! JavaScript value, object, closure and lexical environment semantics to the
//! shared Runtime. Its production dependency graph intentionally excludes the
//! parser, compiler and Core IR implementation crates.

#![deny(missing_docs)]

mod vm;

pub use ogma_runtime::PromiseReaction;

pub use ogma_bytecode::{
    ModuleDescriptor, ModuleExport, ModuleExportKind, ModuleImport, ModuleImportKind,
};

pub use vm::{
    CancellationToken, ExecutableFunctionInfo, ExecutableModule, ExecutionCompletion,
    ExecutionFrameKind, ExecutionFrameSnapshot, ExecutionFrameToken, ExecutionInterruption,
    ExecutionOptions, ExecutionPollError, ExecutionReport, Host, HostCallCompletion,
    HostCallContext, HostCallRoot, HostError, InstructionLocation, InterpreterError,
    ModuleBindingLink, NativeExecutionPollError, NoHost, ScopedHostValue,
    stable_host_capability_identity,
};

#[cfg(any(debug_assertions, feature = "debugger"))]
pub use vm::{
    Breakpoint, CodeGeneration, DebugSourceFile, DebugValue, DebuggerError, DebuggerEvent,
    DebuggerHandle, DebuggerPort, DebuggerSession, ExceptionEvent, InlineFrame, InspectedObject,
    InspectedProperty, NativeDebugBinding, NativeDebugFunction, NativeDebugRange,
    NativeDebugSafepoint, NativeDebugTargetCapabilities, ScopeSnapshot, SourceLocation,
    SourcePosition, StackFrameSnapshot, StoppedEvent, VariableSnapshot,
};

/// OGMB container version consumed by the interpreter.
pub const INPUT_FORMAT_VERSION: u16 = ogma_bytecode::FORMAT_VERSION;

#[cfg(test)]
mod tests {
    #[test]
    fn interpreter_uses_the_existing_portable_bytecode_version() {
        assert_eq!(super::INPUT_FORMAT_VERSION, 1);
    }
}
