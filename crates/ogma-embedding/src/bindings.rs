//! Static Rust export modules, transactional host registration and TypeScript declarations.
//!
//! Generated declarations and static module registration consume the same
//! immutable descriptors. Typed adapters use checked primitive, owned record,
//! enum and scoped-value mappings without exposing Rust memory layout.

use std::fmt::Write as _;
use std::future::Future;

use crate::exports::{validate_export_function_descriptor, validate_export_type_descriptor};
use crate::typed_bindings::argument_count_error;
use crate::{
    ABI_MINOR, ABI_VERSION, AsyncHostCall, AsyncHostCompletion, AsyncHostValue,
    EXPORT_METADATA_ABI_MAJOR, EXPORT_METADATA_ABI_MINOR, ExportFunctionDescriptor, ExportReceiver,
    ExportRegistrationError, ExportTypeDescriptor, ExportValueKind, ExportValueTypeDescriptor,
    ExportedTypeKind, FromOgmaValue, HostCallCompletion, HostCallContext, HostError,
    HostFunctionDescriptor, HostFunctionSlot, HostRegistrationError, OgmaType, ToOgmaValue, Value,
};

/// Static descriptor shared by module registration and declaration generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportModuleDescriptor {
    /// Export metadata schema major version.
    pub metadata_abi_major: u16,
    /// Minimum export metadata schema minor version.
    pub metadata_abi_minor: u16,
    /// Minimum Runtime ABI major version.
    pub runtime_abi_major: u16,
    /// Minimum Runtime ABI minor version.
    pub runtime_abi_minor: u16,
    /// Stable module specifier used by TypeScript consumers.
    pub specifier: &'static str,
    /// Module version included in generated declarations.
    pub version: &'static str,
    /// Capabilities required by every function in the module.
    pub required_capabilities: u64,
    /// Complete function descriptor table for this module.
    pub functions: &'static [&'static ExportFunctionDescriptor],
    /// Types made visible by this module.
    pub types: &'static [&'static ExportTypeDescriptor],
}

type ExportHostCallback = dyn for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
    + 'static;
type ExportAsyncHostCallback = dyn for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
    + 'static;

enum ExportBindingCallback {
    Sync(Box<ExportHostCallback>),
    Async(Box<ExportAsyncHostCallback>),
}

/// A descriptor paired with a checked adapter inferred from a Rust function pointer.
pub struct ExportFunctionBinding {
    descriptor: &'static ExportFunctionDescriptor,
    signature: String,
    callback: ExportBindingCallback,
}

impl ExportFunctionBinding {
    fn from_callback<F>(
        descriptor: &'static ExportFunctionDescriptor,
        signature: String,
        callback: F,
    ) -> Self
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        Self {
            descriptor,
            signature,
            callback: ExportBindingCallback::Sync(Box::new(callback)),
        }
    }

    fn from_async_callback<F>(
        descriptor: &'static ExportFunctionDescriptor,
        signature: String,
        callback: F,
    ) -> Self
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
            + 'static,
    {
        Self {
            descriptor,
            signature,
            callback: ExportBindingCallback::Async(Box::new(callback)),
        }
    }

    /// Creates a callback adapter that may capture application-owned shared service state.
    ///
    /// This lower-level adapter does not infer Rust argument/result types. The callback must
    /// enforce the argument and completion contract described by the descriptor; the Runtime
    /// still validates descriptor metadata, capabilities, effects and callback lifecycle.
    pub fn with_host_callback<F>(descriptor: &'static ExportFunctionDescriptor, callback: F) -> Self
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<HostCallCompletion, HostError>
            + 'static,
    {
        Self::from_callback(descriptor, descriptor.signature.to_owned(), callback)
    }

    /// Creates an asynchronous callback adapter that may capture shared Provider state.
    ///
    /// The callback must honor the descriptor metadata and return a Promise-backed
    /// AsyncHostCall; scheduling and completion remain owned by the existing Runtime pump.
    pub fn with_async_host_callback<F>(
        descriptor: &'static ExportFunctionDescriptor,
        callback: F,
    ) -> Self
    where
        F: for<'a> Fn(&mut HostCallContext<'a>, &[Value]) -> Result<AsyncHostCall, HostError>
            + 'static,
    {
        Self::from_async_callback(descriptor, descriptor.signature.to_owned(), callback)
    }
}

macro_rules! export_function_binding_factory {
    ($plain:ident, $fallible:ident, $async_plain:ident, $async_fallible:ident, $arity:literal $(, $argument_type:ident => $argument_name:ident @ $index:literal)*) => {
        impl ExportFunctionBinding {
            /// Creates a checked adapter for a Rust function returning a supported value.
            #[doc(hidden)]
            pub fn $plain<R $(, $argument_type)*>(
                descriptor: &'static ExportFunctionDescriptor,
                function: fn($($argument_type),*) -> R,
            ) -> Self
            where
                $($argument_type: FromOgmaValue + 'static,)*
                R: ToOgmaValue + 'static,
            {
                let argument_types: Vec<String> =
                    vec![$(<$argument_type as OgmaType>::rust_type_name()),*];
                let signature = format!(
                    "fn({}) -> {}",
                    argument_types.join(", "),
                    <R as OgmaType>::rust_type_name(),
                );
                Self::from_callback(descriptor, signature, move |call, arguments| {
                    if arguments.len() != $arity {
                        return Err(argument_count_error(call, $arity, arguments.len()));
                    }
                    $(let $argument_name = <$argument_type as FromOgmaValue>::from_ogma_value(
                        call,
                        arguments[$index],
                    )?;)*
                    let result = function($($argument_name),*);
                    let value = result.to_ogma_value(call)?;
                    Ok(HostCallCompletion::Normal(value))
                })
            }

            /// Creates a checked adapter that maps Rust Err(E) to a JavaScript throw completion.
            #[doc(hidden)]
            pub fn $fallible<T, E $(, $argument_type)*>(
                descriptor: &'static ExportFunctionDescriptor,
                function: fn($($argument_type),*) -> Result<T, E>,
            ) -> Self
            where
                $($argument_type: FromOgmaValue + 'static,)*
                T: ToOgmaValue + 'static,
                E: ToOgmaValue + 'static,
            {
                let argument_types: Vec<String> =
                    vec![$(<$argument_type as OgmaType>::rust_type_name()),*];
                let signature = format!(
                    "fn({}) -> {}",
                    argument_types.join(", "),
                    <Result<T, E> as OgmaType>::rust_type_name(),
                );
                Self::from_callback(descriptor, signature, move |call, arguments| {
                    if arguments.len() != $arity {
                        return Err(argument_count_error(call, $arity, arguments.len()));
                    }
                    $(let $argument_name = <$argument_type as FromOgmaValue>::from_ogma_value(
                        call,
                        arguments[$index],
                    )?;)*
                    match function($($argument_name),*) {
                        Ok(value) => {
                            let value = value.to_ogma_value(call)?;
                            Ok(HostCallCompletion::Normal(value))
                        }
                        Err(error) => {
                            let error = error.to_ogma_value(call)?;
                            Ok(HostCallCompletion::Throw(error))
                        }
                    }
                })
            }

            /// Creates an asynchronous adapter for a Rust function returning a supported value.
            #[doc(hidden)]
            pub fn $async_plain<R, Fut $(, $argument_type)*>(
                descriptor: &'static ExportFunctionDescriptor,
                function: fn($($argument_type),*) -> Fut,
            ) -> Self
            where
                $($argument_type: FromOgmaValue + Send + 'static,)*
                R: ToOgmaValue + Send + 'static,
                Fut: Future<Output = R> + Send + 'static,
            {
                let argument_types: Vec<String> =
                    vec![$(<$argument_type as OgmaType>::rust_type_name()),*];
                let signature = format!(
                    "async fn({}) -> {}",
                    argument_types.join(", "),
                    <R as OgmaType>::rust_type_name(),
                );
                Self::from_async_callback(descriptor, signature, move |call, arguments| {
                    if arguments.len() != $arity {
                        return Err(argument_count_error(call, $arity, arguments.len()));
                    }
                    $(let $argument_name = <$argument_type as FromOgmaValue>::from_ogma_value(
                        call,
                        arguments[$index],
                    )?;)*
                    let promise = call.create_pending_promise().map_err(HostError::Runtime)?;
                    let future = function($($argument_name),*);
                    let future = async move {
                        let result = future.await;
                        AsyncHostCompletion::Fulfilled(AsyncHostValue::new(result))
                    };
                    Ok(AsyncHostCall::new(promise, future))
                })
            }

            /// Creates an asynchronous adapter that maps Rust Err(E) to Promise rejection.
            #[doc(hidden)]
            pub fn $async_fallible<T, E, Fut $(, $argument_type)*>(
                descriptor: &'static ExportFunctionDescriptor,
                function: fn($($argument_type),*) -> Fut,
            ) -> Self
            where
                $($argument_type: FromOgmaValue + Send + 'static,)*
                T: ToOgmaValue + Send + 'static,
                E: ToOgmaValue + Send + 'static,
                Fut: Future<Output = Result<T, E>> + Send + 'static,
            {
                let argument_types: Vec<String> =
                    vec![$(<$argument_type as OgmaType>::rust_type_name()),*];
                let signature = format!(
                    "async fn({}) -> {}",
                    argument_types.join(", "),
                    <Result<T, E> as OgmaType>::rust_type_name(),
                );
                Self::from_async_callback(descriptor, signature, move |call, arguments| {
                    if arguments.len() != $arity {
                        return Err(argument_count_error(call, $arity, arguments.len()));
                    }
                    $(let $argument_name = <$argument_type as FromOgmaValue>::from_ogma_value(
                        call,
                        arguments[$index],
                    )?;)*
                    let promise = call.create_pending_promise().map_err(HostError::Runtime)?;
                    let future = function($($argument_name),*);
                    let future = async move {
                        match future.await {
                            Ok(result) => AsyncHostCompletion::Fulfilled(
                                AsyncHostValue::new(result)
                            ),
                            Err(error) => AsyncHostCompletion::Rejected(
                                AsyncHostValue::new(error)
                            ),
                        }
                    };
                    Ok(AsyncHostCall::new(promise, future))
                })
            }
        }
    };
}

export_function_binding_factory!(
    from_fn0,
    from_fn0_result,
    from_async_fn0,
    from_async_fn0_result,
    0
);
export_function_binding_factory!(from_fn1, from_fn1_result, from_async_fn1, from_async_fn1_result, 1, A0 => arg0 @ 0);
export_function_binding_factory!(from_fn2, from_fn2_result, from_async_fn2, from_async_fn2_result, 2, A0 => arg0 @ 0, A1 => arg1 @ 1);
export_function_binding_factory!(from_fn3, from_fn3_result, from_async_fn3, from_async_fn3_result, 3, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2);
export_function_binding_factory!(from_fn4, from_fn4_result, from_async_fn4, from_async_fn4_result, 4, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3);
export_function_binding_factory!(from_fn5, from_fn5_result, from_async_fn5, from_async_fn5_result, 5, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4);
export_function_binding_factory!(from_fn6, from_fn6_result, from_async_fn6, from_async_fn6_result, 6, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5);
export_function_binding_factory!(from_fn7, from_fn7_result, from_async_fn7, from_async_fn7_result, 7, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6);
export_function_binding_factory!(from_fn8, from_fn8_result, from_async_fn8, from_async_fn8_result, 8, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7);
export_function_binding_factory!(from_fn9, from_fn9_result, from_async_fn9, from_async_fn9_result, 9, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8);
export_function_binding_factory!(from_fn10, from_fn10_result, from_async_fn10, from_async_fn10_result, 10, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9);
export_function_binding_factory!(from_fn11, from_fn11_result, from_async_fn11, from_async_fn11_result, 11, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10);
export_function_binding_factory!(from_fn12, from_fn12_result, from_async_fn12, from_async_fn12_result, 12, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10, A11 => arg11 @ 11);
export_function_binding_factory!(from_fn13, from_fn13_result, from_async_fn13, from_async_fn13_result, 13, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10, A11 => arg11 @ 11, A12 => arg12 @ 12);
export_function_binding_factory!(from_fn14, from_fn14_result, from_async_fn14, from_async_fn14_result, 14, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10, A11 => arg11 @ 11, A12 => arg12 @ 12, A13 => arg13 @ 13);
export_function_binding_factory!(from_fn15, from_fn15_result, from_async_fn15, from_async_fn15_result, 15, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10, A11 => arg11 @ 11, A12 => arg12 @ 12, A13 => arg13 @ 13, A14 => arg14 @ 14);
export_function_binding_factory!(from_fn16, from_fn16_result, from_async_fn16, from_async_fn16_result, 16, A0 => arg0 @ 0, A1 => arg1 @ 1, A2 => arg2 @ 2, A3 => arg3 @ 3, A4 => arg4 @ 4, A5 => arg5 @ 5, A6 => arg6 @ 6, A7 => arg7 @ 7, A8 => arg8 @ 8, A9 => arg9 @ 9, A10 => arg10 @ 10, A11 => arg11 @ 11, A12 => arg12 @ 12, A13 => arg13 @ 13, A14 => arg14 @ 14, A15 => arg15 @ 15);

/// Successfully registered descriptor/slot pair retained for declaration parity.
pub(crate) struct RegisteredExportFunction {
    pub(crate) descriptor: &'static ExportFunctionDescriptor,
    pub(crate) slot: HostFunctionSlot,
}

fn valid_module_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.chars().any(char::is_control)
        && !value.contains("*/")
}

fn validate_module_descriptor(
    module: &ExportModuleDescriptor,
) -> Result<(), ExportRegistrationError> {
    if module.metadata_abi_major != EXPORT_METADATA_ABI_MAJOR
        || module.metadata_abi_minor > EXPORT_METADATA_ABI_MINOR
    {
        return Err(ExportRegistrationError::MetadataVersionMismatch);
    }
    if module.runtime_abi_major != ABI_VERSION || module.runtime_abi_minor > ABI_MINOR {
        return Err(ExportRegistrationError::RuntimeAbiMismatch);
    }
    if !valid_module_text(module.specifier) || !valid_module_text(module.version) {
        return Err(ExportRegistrationError::InvalidModuleDescriptor);
    }

    for (index, function) in module.functions.iter().enumerate() {
        validate_export_function_descriptor(function)?;
        qualified_name_parts(function.name)?;
        if module.functions[..index]
            .iter()
            .any(|prior| prior.function_id == function.function_id || prior.name == function.name)
        {
            return Err(ExportRegistrationError::InvalidModuleDescriptor);
        }
    }
    for (index, exported_type) in module.types.iter().enumerate() {
        validate_export_type_descriptor(exported_type)?;
        qualified_name_parts(exported_type.name)?;
        if module.types[..index].iter().any(|prior| {
            prior.type_id == exported_type.type_id
                || prior.name == exported_type.name
                || prior.rust_path == exported_type.rust_path
        }) {
            return Err(ExportRegistrationError::InvalidModuleDescriptor);
        }
    }
    Ok(())
}

/// Returns the deterministic reserved global name used by bundled Host Module shims.
///
/// The two independent FNV-1a hashes keep JavaScript identifiers bounded and valid
/// without exposing the source module specifier or export name as global properties.
#[must_use]
pub fn export_module_binding_global_name(module_specifier: &str, export_name: &str) -> String {
    fn hash(bytes: &[u8], offset: u64) -> u64 {
        bytes.iter().fold(offset, |value, byte| {
            (value ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    format!(
        "__ogma_host_{:016x}_{:016x}",
        hash(module_specifier.as_bytes(), 0xcbf2_9ce4_8422_2325),
        hash(export_name.as_bytes(), 0x8422_2325_cbf2_9ce4),
    )
}

impl crate::Context<'_> {
    /// Registers the complete static module table as one transaction.
    ///
    /// Every function descriptor must have exactly one generated typed adapter.
    /// Module and function capability masks are combined and enforced by the
    /// existing HostFunctionRegistry on each invocation. Failed registration
    /// rolls back every slot created by this call.
    pub fn register_export_module(
        &mut self,
        module: &'static ExportModuleDescriptor,
        bindings: impl IntoIterator<Item = ExportFunctionBinding>,
    ) -> Result<Vec<HostFunctionSlot>, ExportRegistrationError> {
        validate_module_descriptor(module)?;
        // Preflight the complete declaration surface before publishing any host
        // function. A successful registration must always be renderable as .d.ts.
        let mut declaration_preflight = String::new();
        render_module_declaration(module, module.functions, &mut declaration_preflight)?;
        if self
            .exported_modules
            .iter()
            .any(|registered| registered.specifier == module.specifier)
        {
            return Err(ExportRegistrationError::DuplicateModuleSpecifier);
        }
        if module
            .functions
            .iter()
            .any(|descriptor| descriptor.receiver != ExportReceiver::None)
        {
            return Err(ExportRegistrationError::UnsupportedTypeMapping);
        }

        let mut supplied = Vec::new();
        for binding in bindings {
            if supplied.len() >= module.functions.len() {
                return Err(ExportRegistrationError::FunctionBindingMismatch);
            }
            supplied
                .try_reserve(1)
                .map_err(|_| ExportRegistrationError::AllocationFailed)?;
            supplied.push(binding);
        }
        if supplied.len() != module.functions.len() {
            return Err(ExportRegistrationError::FunctionBindingMismatch);
        }

        let mut planned = Vec::new();
        planned
            .try_reserve(module.functions.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;
        for descriptor in module.functions {
            let mut matches = supplied
                .iter()
                .enumerate()
                .filter(|(_, binding)| binding.descriptor.function_id == descriptor.function_id);
            let Some((index, _)) = matches.next() else {
                return Err(ExportRegistrationError::FunctionBindingMismatch);
            };
            if matches.next().is_some() || supplied[index].descriptor != *descriptor {
                return Err(ExportRegistrationError::FunctionBindingMismatch);
            }
            if descriptor.receiver != ExportReceiver::None {
                return Err(ExportRegistrationError::UnsupportedTypeMapping);
            }
            if supplied[index].signature != descriptor.signature {
                return Err(ExportRegistrationError::FunctionBindingMismatch);
            }
            let binding = supplied.swap_remove(index);
            let host_name = format!("{}/{}", module.specifier, descriptor.name);
            if host_name.len() > 128 {
                return Err(ExportRegistrationError::InvalidModuleDescriptor);
            }
            if self
                .registered_export_functions
                .borrow()
                .iter()
                .any(|registered| registered.descriptor.function_id == descriptor.function_id)
            {
                return Err(ExportRegistrationError::HostRegistration(
                    HostRegistrationError::DuplicateFunctionId,
                ));
            }
            planned.push((*descriptor, host_name, binding.callback));
        }
        if !supplied.is_empty() {
            return Err(ExportRegistrationError::FunctionBindingMismatch);
        }

        let mut new_types: Vec<&'static ExportTypeDescriptor> = Vec::new();
        new_types
            .try_reserve(module.types.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;
        for descriptor in module.types {
            if let Some(existing) = self
                .exported_types
                .iter()
                .copied()
                .find(|existing| existing.type_id == descriptor.type_id)
            {
                if !std::ptr::eq(existing, *descriptor) {
                    return Err(ExportRegistrationError::DuplicateTypeId);
                }
                continue;
            }
            if self
                .exported_types
                .iter()
                .any(|existing| existing.name == descriptor.name)
                || new_types
                    .iter()
                    .any(|existing| existing.name == descriptor.name)
            {
                return Err(ExportRegistrationError::DuplicateTypeName);
            }
            new_types.push(*descriptor);
        }

        self.exported_modules
            .try_reserve(1)
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;
        self.exported_types
            .try_reserve(new_types.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;
        self.registered_export_functions
            .borrow_mut()
            .try_reserve(planned.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;

        let mut slots = Vec::new();
        slots
            .try_reserve(planned.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;
        let mut registered = Vec::new();
        registered
            .try_reserve(planned.len())
            .map_err(|_| ExportRegistrationError::AllocationFailed)?;

        for (descriptor, host_name, callback) in planned {
            let registration = HostFunctionDescriptor::new(descriptor.function_id, host_name)
                .requiring_capabilities(
                    module.required_capabilities | descriptor.required_capabilities,
                )
                .with_effects(descriptor.effects);
            let result = match callback {
                ExportBindingCallback::Sync(callback) => {
                    self.register_host_function(registration, callback)
                }
                ExportBindingCallback::Async(callback) => {
                    self.register_async_host_function(registration, callback)
                }
            };
            match result {
                Ok(slot) => {
                    slots.push(slot);
                    registered.push(RegisteredExportFunction { descriptor, slot });
                }
                Err(error) => {
                    let mut rollback_succeeded = true;
                    for slot in slots.iter().rev() {
                        if self.unregister_host_function(*slot).is_err() {
                            rollback_succeeded = false;
                        }
                    }
                    return Err(if rollback_succeeded {
                        ExportRegistrationError::HostRegistration(error)
                    } else {
                        ExportRegistrationError::RegistrationRollbackFailed
                    });
                }
            }
        }

        self.exported_types.extend(new_types);
        self.registered_export_functions
            .borrow_mut()
            .extend(registered);
        self.exported_modules.push(module);
        Ok(slots)
    }

    /// Returns descriptors for generated functions that remain registered.
    #[must_use]
    pub fn exported_functions(&self) -> Vec<&'static ExportFunctionDescriptor> {
        self.registered_export_functions
            .borrow()
            .iter()
            .map(|registered| registered.descriptor)
            .collect()
    }

    /// Returns registered static module descriptors.
    #[must_use]
    pub fn exported_modules(&self) -> &[&'static ExportModuleDescriptor] {
        &self.exported_modules
    }

    /// Installs this module's registered Host Functions as private globals used by
    /// generated application-bundle ESM shims.
    ///
    /// The Host Function slots remain owned by the existing Context registry. The
    /// global object only stores ordinary Runtime function values backed by those
    /// generation-checked slots; it does not create another callback or dispatch table.
    pub fn install_export_module_bindings(&mut self, module_specifier: &str) -> Result<(), String> {
        let module = self
            .exported_modules
            .iter()
            .copied()
            .find(|module| module.specifier == module_specifier)
            .ok_or_else(|| format!("Host Module {module_specifier:?} is not registered"))?;
        let bindings = {
            let registered = self.registered_export_functions.borrow();
            module
                .functions
                .iter()
                .map(|descriptor| {
                    registered
                        .iter()
                        .find(|entry| std::ptr::eq(entry.descriptor, *descriptor))
                        .map(|entry| (descriptor.name.to_owned(), entry.slot))
                        .ok_or_else(|| {
                            format!(
                                "Host Module {module_specifier:?} has no active callback for export {:?}",
                                descriptor.name
                            )
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let global = self
            .global_this()
            .map_err(|error| format!("cannot access application global object: {error:?}"))?;

        for (export_name, slot) in bindings {
            let global_name = export_module_binding_global_name(module_specifier, &export_name);
            let existing = self.get_property(global, &global_name).map_err(|error| {
                format!("cannot inspect reserved Host Module binding: {error:?}")
            })?;
            if existing.value_type() != crate::ValueType::Undefined {
                return Err(format!(
                    "reserved Host Module binding {global_name:?} is already occupied"
                ));
            }

            let handle = self
                .create_host_function(slot)
                .map_err(|error| format!("cannot create Host Module function root: {error:?}"))?;
            let value = match self.resolve(handle) {
                Ok(value) => value,
                Err(error) => {
                    let _ = self.release(handle);
                    return Err(format!(
                        "cannot resolve Host Module function root: {error:?}"
                    ));
                }
            };
            let define = self.define_own_data_property(global, &global_name, value);
            let release = self.release(handle);
            if let Err(error) = define {
                let _ = release;
                return Err(format!(
                    "cannot install Host Module binding {global_name:?}: {error:?}"
                ));
            }
            release.map_err(|error| {
                format!("cannot release temporary Host Module function root: {error:?}")
            })?;
        }
        Ok(())
    }

    /// Looks up an active generated function using its module specifier and public name.
    #[must_use]
    pub fn lookup_exported_function(
        &self,
        module_specifier: &str,
        name: &str,
    ) -> Option<&'static ExportFunctionDescriptor> {
        let module = self
            .exported_modules
            .iter()
            .copied()
            .find(|module| module.specifier == module_specifier)?;
        self.registered_export_functions
            .borrow()
            .iter()
            .find(|registered| {
                registered.descriptor.name == name
                    && module
                        .functions
                        .iter()
                        .any(|function| std::ptr::eq(*function, registered.descriptor))
            })
            .map(|registered| registered.descriptor)
    }

    /// Generates deterministic ambient TypeScript declarations from active module registrations.
    ///
    /// The declaration source is the same descriptor catalogue used for host
    /// registration. Unsupported names and value kinds return an explicit error;
    /// the generator never widens an unsupported value to `any`.
    pub fn generate_typescript_declarations(&self) -> Result<String, ExportRegistrationError> {
        let registered = self.registered_export_functions.borrow();
        let mut modules = self.exported_modules.clone();
        modules.sort_by(|left, right| left.specifier.cmp(right.specifier));
        let mut output = String::from(
            "// Generated by Ogma from validated Rust export metadata. Do not edit.\n\n",
        );
        for module in modules {
            let functions = registered
                .iter()
                .filter(|entry| {
                    module
                        .functions
                        .iter()
                        .any(|descriptor| std::ptr::eq(*descriptor, entry.descriptor))
                })
                .map(|entry| entry.descriptor)
                .collect::<Vec<_>>();
            render_module_declaration(module, &functions, &mut output)?;
        }
        Ok(output)
    }
}

fn is_typescript_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start = first == '_' || first == '$' || first.is_ascii_alphabetic();
    valid_start
        && chars.all(|character| {
            character == '_' || character == '$' || character.is_ascii_alphanumeric()
        })
        && !matches!(
            value,
            "arguments"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "eval"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "package"
                | "private"
                | "protected"
                | "public"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
                | "type"
                | "namespace"
                | "module"
        )
}

fn qualified_name_parts(value: &str) -> Result<Vec<&str>, ExportRegistrationError> {
    let parts = value.split('.').collect::<Vec<_>>();
    if parts.iter().all(|part| is_typescript_identifier(part)) {
        Ok(parts)
    } else {
        Err(ExportRegistrationError::InvalidTypeScriptName)
    }
}

fn quote_ts_string(value: &str) -> String {
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            character if character.is_control() => {
                let _ = write!(quoted, "\\u{:04x}", character as u32);
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn quote_ts_property(value: &str) -> String {
    if is_typescript_identifier(value) {
        value.to_owned()
    } else {
        quote_ts_string(value)
    }
}

fn typescript_type(
    descriptor: ExportValueTypeDescriptor,
    types: &[&ExportTypeDescriptor],
) -> Result<String, ExportRegistrationError> {
    Ok(match descriptor.kind {
        ExportValueKind::Unit => "void".to_owned(),
        ExportValueKind::Bool => "boolean".to_owned(),
        ExportValueKind::I8
        | ExportValueKind::I16
        | ExportValueKind::I32
        | ExportValueKind::I64
        | ExportValueKind::U8
        | ExportValueKind::U16
        | ExportValueKind::U32
        | ExportValueKind::U64
        | ExportValueKind::F32
        | ExportValueKind::F64 => "number".to_owned(),
        ExportValueKind::String | ExportValueKind::Str => "string".to_owned(),
        ExportValueKind::Object => {
            let matches = types
                .iter()
                .filter(|ty| {
                    ty.rust_path
                        .rsplit("::")
                        .next()
                        .is_some_and(|name| name == descriptor.rust_type)
                })
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(ExportRegistrationError::UnsupportedTypeMapping);
            }
            qualified_name_parts(matches[0].name)?;
            matches[0].name.to_owned()
        }
        ExportValueKind::Option => {
            if descriptor.arguments.len() != 1 {
                return Err(ExportRegistrationError::InvalidFunctionDescriptor);
            }
            format!(
                "{} | undefined",
                typescript_type(descriptor.arguments[0], types)?
            )
        }
        ExportValueKind::Result => {
            if descriptor.arguments.len() != 2 {
                return Err(ExportRegistrationError::InvalidFunctionDescriptor);
            }
            let ok = typescript_type(descriptor.arguments[0], types)?;
            let error = typescript_type(descriptor.arguments[1], types)?;
            format!(
                "{{ readonly __ogma_result: \"ok\"; readonly value: {ok} }} | {{ readonly __ogma_result: \"err\"; readonly error: {error} }}"
            )
        }
    })
}

fn typescript_return_type(
    descriptor: ExportValueTypeDescriptor,
    types: &[&ExportTypeDescriptor],
) -> Result<(String, Option<String>), ExportRegistrationError> {
    let mut thrown_types = vec!["string".to_owned()];
    let result_type = if descriptor.kind == ExportValueKind::Result {
        if descriptor.arguments.len() != 2 {
            return Err(ExportRegistrationError::InvalidFunctionDescriptor);
        }
        thrown_types.push(typescript_type(descriptor.arguments[1], types)?);
        typescript_type(descriptor.arguments[0], types)?
    } else {
        typescript_type(descriptor, types)?
    };
    thrown_types.sort();
    thrown_types.dedup();
    Ok((result_type, Some(thrown_types.join(" | "))))
}

fn add_throws_annotation(declaration: &mut String, error_type: Option<String>) {
    if let Some(error_type) = error_type {
        *declaration = declaration.replace(" */", &format!(" * @throws {{{error_type}}}\n */"));
    }
}

fn write_namespaced_declaration(output: &mut String, namespaces: &[&str], declaration: &str) {
    for (depth, namespace) in namespaces.iter().enumerate() {
        let indent = "  ".repeat(depth + 1);
        let _ = writeln!(output, "{indent}export namespace {namespace} {{");
    }
    let indent = "  ".repeat(namespaces.len() + 1);
    for line in declaration.lines() {
        let _ = writeln!(output, "{indent}{line}");
    }
    for depth in (0..namespaces.len()).rev() {
        let indent = "  ".repeat(depth + 1);
        let _ = writeln!(output, "{indent}}}");
    }
}

fn render_method_signature(
    descriptor: &ExportFunctionDescriptor,
    types: &[&ExportTypeDescriptor],
) -> Result<String, ExportRegistrationError> {
    let parts = qualified_name_parts(descriptor.name)?;
    let method_name = parts
        .last()
        .copied()
        .ok_or(ExportRegistrationError::InvalidTypeScriptName)?;
    let mut parameters = Vec::new();
    for parameter in descriptor.parameters {
        if !is_typescript_identifier(parameter.name) {
            return Err(ExportRegistrationError::InvalidTypeScriptName);
        }
        parameters.push(format!(
            "{}: {}",
            parameter.name,
            typescript_type(parameter.value_type, types)?
        ));
    }
    let (result_type, thrown_type) = typescript_return_type(descriptor.result, types)?;
    let declaration = format!(
        "{}({}): {};",
        method_name,
        parameters.join(", "),
        result_type
    );
    let mut annotated = format!(
        "/** @ogma-function-id {}\n * @ogma-signature {}\n * @ogma-required-capabilities 0x{:016x}\n */\n{}",
        descriptor.function_id, descriptor.signature, descriptor.required_capabilities, declaration
    );
    if descriptor.effects != 0 {
        annotated = annotated.replace(
            " */",
            &format!(" * @ogma-effects 0x{:08x}\n */", descriptor.effects),
        );
    }
    add_throws_annotation(&mut annotated, thrown_type);
    Ok(annotated)
}

fn render_type_declaration(
    descriptor: &ExportTypeDescriptor,
    functions: &[&ExportFunctionDescriptor],
    types: &[&ExportTypeDescriptor],
    output: &mut String,
) -> Result<(), ExportRegistrationError> {
    let parts = qualified_name_parts(descriptor.name)?;
    let (namespaces, name) = parts.split_at(parts.len() - 1);
    let mut methods = functions
        .iter()
        .copied()
        .filter(|function| {
            function.receiver != crate::ExportReceiver::None
                && function
                    .rust_path
                    .rsplit_once("::")
                    .is_some_and(|(owner, _)| owner == descriptor.rust_path)
        })
        .collect::<Vec<_>>();
    methods.sort_by(|left, right| left.name.cmp(right.name));

    for method in &methods {
        let method_name = qualified_name_parts(method.name)?
            .last()
            .copied()
            .ok_or(ExportRegistrationError::InvalidTypeScriptName)?;
        let conflicts_with_field = match descriptor.kind {
            ExportedTypeKind::Struct => descriptor
                .fields
                .iter()
                .any(|field| field.name == method_name),
            ExportedTypeKind::Enum => descriptor
                .variants
                .iter()
                .any(|variant| variant.fields.iter().any(|field| field.name == method_name)),
        };
        let conflicts_with_enum_tag =
            descriptor.kind == ExportedTypeKind::Enum && method_name == "__ogma_variant";
        if conflicts_with_field || conflicts_with_enum_tag {
            return Err(ExportRegistrationError::InvalidTypeScriptName);
        }
    }

    let declaration = match descriptor.kind {
        ExportedTypeKind::Struct => {
            let mut body = format!("export interface {} {{\n", name[0]);
            let mut fields = descriptor.fields.iter().collect::<Vec<_>>();
            fields.sort_by(|left, right| left.name.cmp(right.name));
            for field in fields {
                let value_type = typescript_type(field.value_type, types)?;
                let _ = writeln!(
                    body,
                    "  readonly {}: {};",
                    quote_ts_property(field.name),
                    value_type
                );
            }
            for method in methods {
                for line in render_method_signature(method, types)?.lines() {
                    let _ = writeln!(body, "  {line}");
                }
            }
            body.push('}');
            body
        }
        ExportedTypeKind::Enum => {
            let mut variants = descriptor.variants.iter().collect::<Vec<_>>();
            variants.sort_by(|left, right| left.name.cmp(right.name));
            let mut members = Vec::new();
            for variant in variants {
                let mut member = format!(
                    "{{ readonly __ogma_variant: {}; ",
                    quote_ts_string(variant.name)
                );
                let mut fields = variant.fields.iter().collect::<Vec<_>>();
                fields.sort_by(|left, right| left.name.cmp(right.name));
                for field in fields {
                    let value_type = typescript_type(field.value_type, types)?;
                    let _ = write!(
                        member,
                        "readonly {}: {}; ",
                        quote_ts_property(field.name),
                        value_type
                    );
                }
                member.push('}');
                members.push(member);
            }
            let enum_surface = if members.is_empty() {
                "never".to_owned()
            } else {
                members.join(" | ")
            };
            if methods.is_empty() {
                format!("export type {} = {};", name[0], enum_surface)
            } else {
                let mut body = format!("export type {} = ({}) & {{\n", name[0], enum_surface);
                for method in methods {
                    for line in render_method_signature(method, types)?.lines() {
                        let _ = writeln!(body, "  {line}");
                    }
                }
                body.push_str("};");
                body
            }
        }
    };
    write_namespaced_declaration(output, namespaces, &declaration);
    Ok(())
}

fn render_function_declaration(
    descriptor: &ExportFunctionDescriptor,
    types: &[&ExportTypeDescriptor],
    output: &mut String,
) -> Result<(), ExportRegistrationError> {
    let parts = qualified_name_parts(descriptor.name)?;
    let (namespaces, name) = parts.split_at(parts.len() - 1);
    let mut parameters = Vec::new();
    if descriptor.receiver != crate::ExportReceiver::None {
        let owner_path = descriptor
            .rust_path
            .rsplit_once("::")
            .map(|(owner, _)| owner)
            .ok_or(ExportRegistrationError::InvalidTypeScriptName)?;
        let owner = types
            .iter()
            .find(|ty| ty.rust_path == owner_path)
            .ok_or(ExportRegistrationError::InvalidTypeScriptName)?;
        parameters.push(format!("this: {}", owner.name));
    }
    for parameter in descriptor.parameters {
        if !is_typescript_identifier(parameter.name) {
            return Err(ExportRegistrationError::InvalidTypeScriptName);
        }
        parameters.push(format!(
            "{}: {}",
            parameter.name,
            typescript_type(parameter.value_type, types)?
        ));
    }
    let (result_type, thrown_type) = typescript_return_type(descriptor.result, types)?;
    let result_type = if descriptor.effects & crate::EFFECT_MAY_SUSPEND != 0 {
        format!("Promise<{result_type}>")
    } else {
        result_type
    };
    let declaration = format!(
        "export function {}({}): {};",
        name[0],
        parameters.join(", "),
        result_type
    );
    let mut annotated = format!(
        "/** @ogma-function-id {}\n * @ogma-signature {}\n * @ogma-required-capabilities 0x{:016x}\n */\n{}",
        descriptor.function_id, descriptor.signature, descriptor.required_capabilities, declaration
    );
    if descriptor.effects != 0 {
        annotated = annotated.replace(
            " */",
            &format!(" * @ogma-effects 0x{:08x}\n */", descriptor.effects),
        );
    }
    add_throws_annotation(&mut annotated, thrown_type);
    write_namespaced_declaration(output, namespaces, &annotated);
    Ok(())
}

fn render_module_declaration(
    module: &ExportModuleDescriptor,
    functions: &[&ExportFunctionDescriptor],
    output: &mut String,
) -> Result<(), ExportRegistrationError> {
    validate_module_descriptor(module)?;
    for function in functions {
        if function.receiver != crate::ExportReceiver::None {
            let owner_path = function
                .rust_path
                .rsplit_once("::")
                .map(|(owner, _)| owner)
                .ok_or(ExportRegistrationError::InvalidTypeScriptName)?;
            if !module.types.iter().any(|ty| ty.rust_path == owner_path) {
                return Err(ExportRegistrationError::InvalidTypeScriptName);
            }
        }
    }

    let _ = writeln!(
        output,
        "declare module {} {{",
        quote_ts_string(module.specifier)
    );
    let _ = writeln!(
        output,
        "  /** @ogma-version {}\n   * @ogma-metadata-abi {}.{}\n   * @ogma-runtime-abi {}.{}\n   * @ogma-required-capabilities 0x{:016x}\n   */",
        module.version,
        module.metadata_abi_major,
        module.metadata_abi_minor,
        module.runtime_abi_major,
        module.runtime_abi_minor,
        module.required_capabilities
    );

    let mut types = module.types.to_vec();
    types.sort_by(|left, right| left.name.cmp(right.name));
    for descriptor in types {
        render_type_declaration(descriptor, functions, module.types, output)?;
        output.push('\n');
    }

    let mut sorted_functions = functions
        .iter()
        .copied()
        .filter(|descriptor| descriptor.receiver == crate::ExportReceiver::None)
        .collect::<Vec<_>>();
    sorted_functions.sort_by(|left, right| left.name.cmp(right.name));
    for descriptor in sorted_functions {
        render_function_declaration(descriptor, module.types, output)?;
        output.push('\n');
    }
    output.push_str("}\n\n");
    Ok(())
}
