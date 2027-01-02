//! Runtime-side host support for self-contained Ogma application bundles.
//!
//! The library verifies the complete application manifest, bundled executable
//! identity and Runtime ABI before running the portable entrypoint.

#[allow(dead_code)] // The shared verifier source also exposes CLI-only artifact writing helpers.
#[path = "../../ogma-cli/src/artifact.rs"]
mod artifact;
#[path = "../../ogma-cli/src/runner.rs"]
mod runner;
#[allow(dead_code)] // Rust embedding generation is only used by the full CLI.
#[path = "../../ogma-cli/src/rust_codegen.rs"]
mod rust_codegen;

mod cli {
    pub(crate) const EXIT_IO: u8 = 3;
    pub(crate) const EXIT_ARTIFACT: u8 = 5;
    pub(crate) const EXIT_RUNTIME: u8 = 6;
    pub(crate) const EXIT_INTERRUPTED: u8 = 7;
}

use ogma_embedding::{Context, NativeProviderRegistry, OgmaAbiVersion};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use ogma_embedding::{
    NativeF64DebugPollCallback, NativeF64ExecutionContext, NativeF64FunctionDescriptor,
    NativeF64PollCallback,
};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use ogma_hybrid_artifacts::PrimaryExecutionPath;
use ogma_hybrid_artifacts::{HostModuleKind, HybridManifest};
use ogma_packaging::ApplicationManifest;
use serde_json::Value;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::ffi::c_void;
use std::path::{Path, PathBuf};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// Static host state returned by an application-specific initializer.
///
/// Host callbacks remain in the Context's single HostFunctionRegistry. This value
/// only keeps Native Provider descriptors, concrete service objects and bindings
/// alive for the complete Runtime/Context lifetime.
#[derive(Default)]
pub struct ApplicationHostBindings {
    native_providers: NativeProviderRegistry,
}

impl ApplicationHostBindings {
    /// Returns the Provider registry for trusted static descriptor/implementation setup.
    pub fn native_providers_mut(&mut self) -> &mut NativeProviderRegistry {
        &mut self.native_providers
    }

    /// Returns the Provider registry for read-only inspection after initialization.
    #[must_use]
    pub fn native_providers(&self) -> &NativeProviderRegistry {
        &self.native_providers
    }
}

/// Returns the Cargo target triple embedded into this host executable at build time.
pub fn current_target_triple() -> &'static str {
    env!("OGMA_HOST_TARGET_TRIPLE")
}

/// Validates that an application bundle was built for this exact host target.
pub fn validate_application_target(required: &str, current: &str) -> Result<(), String> {
    if required != current {
        return Err(format!(
            "application requires target {required:?}, but bundled host implements {current:?}"
        ));
    }
    Ok(())
}

/// Validates that an app bundle's Runtime ABI requirements are provided by this host.
pub fn validate_runtime_abi(required: &Value, current: OgmaAbiVersion) -> Result<(), String> {
    let required = required
        .as_object()
        .ok_or_else(|| "application manifest Runtime ABI record is not an object".to_owned())?;
    let required_major = required
        .get("major")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| "application manifest Runtime ABI major is missing or invalid".to_owned())?;
    let minimum_minor = required
        .get("minimum_minor")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| {
            "application manifest Runtime ABI minimum_minor is missing or invalid".to_owned()
        })?;
    let required_features = required
        .get("feature_bits")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            "application manifest Runtime ABI feature_bits is missing or invalid".to_owned()
        })?;

    if required_major != current.major {
        return Err(format!(
            "application requires Runtime ABI major {}, but bundled host implements {}",
            required_major, current.major
        ));
    }
    if minimum_minor > current.minor {
        return Err(format!(
            "application requires Runtime ABI minor {} or newer, but bundled host implements {}.{}",
            minimum_minor, current.major, current.minor
        ));
    }
    let unsupported_features = required_features & !current.features;
    if unsupported_features != 0 {
        return Err(format!(
            "application requires Runtime ABI feature bits {unsupported_features:#x} that the bundled host does not implement"
        ));
    }
    Ok(())
}

/// Resolves and verifies the app manifest, bundled host identity and entrypoint.
pub fn resolve_application_entrypoint(manifest_path: &Path) -> Result<PathBuf, String> {
    let manifest_path = std::fs::canonicalize(manifest_path).map_err(|error| {
        format!(
            "cannot resolve application manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let bundle_root = manifest_path
        .parent()
        .ok_or_else(|| "application manifest path has no bundle directory".to_owned())?;

    let manifest_bytes = std::fs::read(&manifest_path).map_err(|error| {
        format!(
            "cannot read application manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let manifest = ApplicationManifest::from_json_strict(&manifest_bytes)
        .map_err(|error| format!("application manifest is invalid strict JSON/schema: {error}"))?;
    validate_application_target(&manifest.target_triple, current_target_triple())?;
    manifest.validate_bundle(bundle_root).map_err(|error| {
        format!("application bundle integrity/contract validation failed: {error}")
    })?;
    validate_runtime_abi(&manifest.runtime_abi, OgmaAbiVersion::current())?;

    let running_host = std::fs::canonicalize(
        std::env::current_exe().map_err(|error| format!("cannot resolve running host: {error}"))?,
    )
    .map_err(|error| format!("cannot canonicalize running host path: {error}"))?;
    let declared_host = std::fs::canonicalize(bundle_root.join(&manifest.runtime_host.path))
        .map_err(|error| format!("cannot resolve bundled application host: {error}"))?;
    if running_host != declared_host {
        return Err(format!(
            "running host {} is not the executable bound by this application manifest ({})",
            running_host.display(),
            declared_host.display()
        ));
    }

    Ok(bundle_root.join(&manifest.entrypoint.path))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct NativeApplicationLibrary {
    // Keep the shared object mapped until all registered native callbacks have finished.
    _library: libloading::Library,
    entries: Vec<NativeEntryRegistration>,
    invocations: Arc<AtomicUsize>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl NativeApplicationLibrary {
    fn invocation_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.invocations)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum NativeF64PollingAbi {
    OneShot,
    PollingV1,
    DebugPollingV2 {
        entry_safepoint_id: u32,
        safepoint_ids: Vec<u32>,
    },
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
struct NativeApplicationLibrary;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct NativeEntryRegistration {
    function_id: String,
    function_name: String,
    symbol: String,
    argument_count: usize,
    work_units: u64,
    polling_abi: NativeF64PollingAbi,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl NativeApplicationLibrary {
    fn load(bundle_root: &Path, manifest: &HybridManifest) -> Result<Self, String> {
        let selected = manifest
            .functions
            .iter()
            .filter_map(|function| match &function.primary_path {
                PrimaryExecutionPath::NativeAot {
                    symbol,
                    calling_convention,
                    signature,
                    ..
                } => Some((function, symbol, calling_convention, signature)),
                PrimaryExecutionPath::PortableInterpreter { .. } => None,
            })
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err("hybrid-candidate manifest has no selected native functions".to_owned());
        }
        if std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH_DETAILS").is_some() {
            for (function, symbol, calling_convention, signature) in &selected {
                println!(
                    "OGMA_NATIVE_SELECTION function_id={} function_name={} symbol={} calling_convention={} signature={}",
                    function.function_id,
                    function.function_name,
                    symbol,
                    calling_convention,
                    signature,
                );
            }
        }

        let library_path = bundle_root.join("app.ogmb.d/native/libogma-app.so");
        // SAFETY: the bundle was validated against the application manifest before this
        // function is called; the shared library remains owned by this struct until after
        // runner::run_artifact_with_initializer has completed.
        let library = unsafe { libloading::Library::new(&library_path) }.map_err(|error| {
            format!(
                "cannot load bundled native application library {}: {error}",
                library_path.display()
            )
        })?;

        let mut ids = std::collections::BTreeSet::new();
        let mut entries = Vec::with_capacity(selected.len());
        for (function, symbol, calling_convention, signature) in selected {
            if calling_convention != "C" {
                return Err(format!(
                    "native function {:?} uses unsupported calling convention {:?}",
                    function.function_id, calling_convention
                ));
            }
            if !ids.insert(function.function_id.clone()) {
                return Err(format!(
                    "native function id {:?} is ambiguous across app modules",
                    function.function_id
                ));
            }
            let (argument_count, work_units, polling_abi) = parse_native_f64_signature(signature)?;
            if argument_count > ogma_embedding::MAX_NATIVE_F64_ARGUMENTS
                || work_units == 0
                || work_units > ogma_embedding::MAX_NATIVE_F64_WORK_UNITS
            {
                return Err(format!(
                    "native function {:?} exceeds the supported F64 entry profile",
                    function.function_id
                ));
            }
            entries.push(NativeEntryRegistration {
                function_id: function.function_id.clone(),
                function_name: function.function_name.clone(),
                symbol: symbol.clone(),
                argument_count,
                work_units,
                polling_abi,
            });
        }
        Ok(Self {
            _library: library,
            entries,
            invocations: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn register(&self, context: &Context) -> Result<(), String> {
        for entry in &self.entries {
            let descriptor = NativeF64FunctionDescriptor::new(
                entry.function_id.clone(),
                entry.function_name.clone(),
                entry.argument_count,
                entry.work_units,
            );
            register_native_f64_entry(
                context,
                &self._library,
                descriptor,
                &entry.symbol,
                entry.argument_count,
                entry.polling_abi.clone(),
                Arc::clone(&self.invocations),
            )?;
            if std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH_DETAILS").is_some() {
                println!(
                    "OGMA_NATIVE_REGISTERED function_id={} function_name={} symbol={} argument_count={}",
                    entry.function_id, entry.function_name, entry.symbol, entry.argument_count
                );
            }
        }
        Ok(())
    }
}

#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
fn parse_native_f64_signature(
    signature: &str,
) -> Result<(usize, u64, NativeF64PollingAbi), String> {
    let (versioned_body, version) = if let Some(body) = signature.strip_suffix(".v1") {
        (body, 1_u8)
    } else if let Some(body) = signature.strip_suffix(".v2") {
        (body, 2_u8)
    } else {
        return Err(format!(
            "unsupported native entry signature version {signature:?}"
        ));
    };
    let (body, polling_abi, work_field) = match version {
        1 => {
            if let Some(body) = versioned_body.strip_prefix("ogma.native-f64-poll:") {
                (body, NativeF64PollingAbi::PollingV1, "max_poll=")
            } else if let Some(body) = versioned_body.strip_prefix("ogma.native-f64:") {
                (body, NativeF64PollingAbi::OneShot, "work=")
            } else {
                return Err(format!(
                    "unsupported native entry signature namespace {signature:?}"
                ));
            }
        }
        2 => {
            let body = versioned_body
                .strip_prefix("ogma.native-f64-debug-poll:")
                .ok_or_else(|| {
                    format!("unsupported version-2 native entry namespace {signature:?}")
                })?;
            (
                body,
                NativeF64PollingAbi::DebugPollingV2 {
                    entry_safepoint_id: 0,
                    safepoint_ids: Vec::new(),
                },
                "max_poll=",
            )
        }
        _ => unreachable!("version is restricted above"),
    };
    let mut fields = body.split(':');
    let argument_count = fields
        .next()
        .and_then(|field| field.strip_prefix("args="))
        .ok_or_else(|| format!("native entry signature {signature:?} is missing its arity"))?
        .parse::<usize>()
        .map_err(|_| format!("native entry signature {signature:?} has an invalid arity"))?;
    if fields.next() != Some("return=f64") {
        return Err(format!(
            "native entry signature {signature:?} must return f64"
        ));
    }
    let work_units = fields
        .next()
        .and_then(|field| field.strip_prefix(work_field))
        .ok_or_else(|| format!("native entry signature {signature:?} is missing its work bound"))?
        .parse::<u64>()
        .map_err(|_| format!("native entry signature {signature:?} has an invalid work bound"))?;

    let polling_abi = match polling_abi {
        NativeF64PollingAbi::DebugPollingV2 { .. } => {
            let entry_safepoint_id = fields
                .next()
                .and_then(|field| field.strip_prefix("entry_poll="))
                .ok_or_else(|| {
                    format!("native entry signature {signature:?} is missing its entry poll ID")
                })?
                .parse::<u32>()
                .map_err(|_| {
                    format!("native entry signature {signature:?} has an invalid entry poll ID")
                })?;
            let safepoint_field = fields
                .next()
                .and_then(|field| field.strip_prefix("safepoints="))
                .ok_or_else(|| {
                    format!("native entry signature {signature:?} is missing its safepoint map")
                })?;
            let safepoint_ids = safepoint_field
                .split(',')
                .map(|field| {
                    field.parse::<u32>().map_err(|_| {
                        format!(
                            "native entry signature {signature:?} contains an invalid safepoint ID"
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if safepoint_ids.is_empty()
                || safepoint_ids.len() > ogma_embedding::MAX_NATIVE_SAFEPOINTS
                || !safepoint_ids.contains(&entry_safepoint_id)
                || safepoint_ids.windows(2).any(|pair| pair[0] >= pair[1])
            {
                return Err(format!(
                    "native entry signature {signature:?} has an invalid or non-deterministic safepoint map"
                ));
            }
            NativeF64PollingAbi::DebugPollingV2 {
                entry_safepoint_id,
                safepoint_ids,
            }
        }
        other => other,
    };
    if fields.next().is_some() {
        return Err(format!(
            "native entry signature {signature:?} contains unknown fields"
        ));
    }
    if argument_count > ogma_embedding::MAX_NATIVE_F64_ARGUMENTS {
        return Err(format!(
            "native entry signature {signature:?} exceeds the supported F64 arity"
        ));
    }
    if work_units == 0 || work_units > ogma_embedding::MAX_NATIVE_F64_WORK_UNITS {
        return Err(format!(
            "native entry signature {signature:?} has a work bound outside the Runtime ABI"
        ));
    }
    Ok((argument_count, work_units, polling_abi))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn register_native_f64_entry(
    context: &Context,
    library: &libloading::Library,
    descriptor: NativeF64FunctionDescriptor,
    symbol: &str,
    arity: usize,
    polling_abi: NativeF64PollingAbi,
    invocations: Arc<AtomicUsize>,
) -> Result<(), String> {
    macro_rules! register {
        ($($argument:ident : $index:tt),*) => {{
            match &polling_abi {
                NativeF64PollingAbi::DebugPollingV2 {
                    entry_safepoint_id,
                    safepoint_ids,
                } => {
                    type Entry = unsafe extern "C" fn(
                        *mut c_void,
                        NativeF64DebugPollCallback,
                        *mut f64
                        $(, $argument: f64)*
                    ) -> u32;
                    let entry: Entry = unsafe {
                        *library
                            .get::<Entry>(symbol.as_bytes())
                            .map_err(|error| format!("native debug-polling symbol {symbol:?} is not exported: {error}"))?
                    };
                    let invocation_counter = Arc::clone(&invocations);
                    let descriptor = descriptor
                        .clone()
                        .with_safepoint_ids(*entry_safepoint_id, safepoint_ids.clone());
                    context
                        .register_native_f64_debug_polling_function(descriptor, move |native, arguments| {
                            let _ = arguments;
                            invocation_counter.fetch_add(1, Ordering::Relaxed);
                            // SAFETY: the callback-scoped Runtime context is valid only
                            // for this synchronous native entry. Generated code passes
                            // stable OGM-65 IDs and does not retain user_data.
                            let user_data = unsafe { native.as_opaque_ptr() };
                            let poll = NativeF64ExecutionContext::debug_poll_callback();
                            let mut result = 0.0_f64;
                            // SAFETY: the signed manifest selects the exact v2 callback
                            // ABI and the shared library remains loaded for Context lifetime.
                            let status = unsafe {
                                entry(user_data, poll, &mut result $(, arguments[$index])*)
                            };
                            native.finish_entry(status, result)
                        })
                        .map_err(|error| format!("cannot register debug-polling native F64 entry {symbol:?}: {error:?}"))?;
                }
                NativeF64PollingAbi::PollingV1 => {
                    type Entry = unsafe extern "C" fn(
                        *mut c_void,
                        NativeF64PollCallback,
                        *mut f64
                        $(, $argument: f64)*
                    ) -> u32;
                    let entry: Entry = unsafe {
                        *library
                            .get::<Entry>(symbol.as_bytes())
                            .map_err(|error| format!("native polling symbol {symbol:?} is not exported: {error}"))?
                    };
                    let invocation_counter = Arc::clone(&invocations);
                    context
                        .register_native_f64_polling_function(descriptor.clone(), move |native, arguments| {
                            let _ = arguments;
                            invocation_counter.fetch_add(1, Ordering::Relaxed);
                            // SAFETY: NativeF64ExecutionContext is valid only for the
                            // synchronous call below; generated code calls the supplied
                            // poll callback before returning and does not retain user_data.
                            let user_data = unsafe { native.as_opaque_ptr() };
                            let poll = NativeF64ExecutionContext::poll_callback();
                            let mut result = 0.0_f64;
                            // SAFETY: the manifest's versioned signature selected this exact
                            // ABI and the library remains loaded for the Context lifetime.
                            let status = unsafe {
                                entry(user_data, poll, &mut result $(, arguments[$index])*)
                            };
                            native.finish_entry(status, result)
                        })
                        .map_err(|error| format!("cannot register polling native F64 entry {symbol:?}: {error:?}"))?;
                }
                NativeF64PollingAbi::OneShot => {
                    let entry: unsafe extern "C" fn($($argument: f64),*) -> f64 = unsafe {
                        *library
                            .get::<unsafe extern "C" fn($($argument: f64),*) -> f64>(symbol.as_bytes())
                            .map_err(|error| format!("native symbol {symbol:?} is not exported: {error}"))?
                    };
                    let invocation_counter = Arc::clone(&invocations);
                    context
                        .register_native_f64_function(descriptor.clone(), move |arguments| {
                            let _ = arguments;
                            invocation_counter.fetch_add(1, Ordering::Relaxed);
                            // SAFETY: VM dispatch checks exact arity and Number values before callback;
                            // the loaded function pointer is kept mapped by NativeApplicationLibrary.
                            unsafe { entry($(arguments[$index]),*) }
                        })
                        .map_err(|error| format!("cannot register native F64 entry {symbol:?}: {error:?}"))?;
                }
            }
        }};
    }
    match arity {
        0 => register!(),
        1 => register!(a0:0),
        2 => register!(a0:0, a1:1),
        3 => register!(a0:0, a1:1, a2:2),
        4 => register!(a0:0, a1:1, a2:2, a3:3),
        5 => register!(a0:0, a1:1, a2:2, a3:3, a4:4),
        6 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5),
        7 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6),
        8 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7),
        9 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8),
        10 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9),
        11 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10),
        12 => register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10, a11:11),
        13 => {
            register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10, a11:11, a12:12)
        }
        14 => {
            register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10, a11:11, a12:12, a13:13)
        }
        15 => {
            register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10, a11:11, a12:12, a13:13, a14:14)
        }
        16 => {
            register!(a0:0, a1:1, a2:2, a3:3, a4:4, a5:5, a6:6, a7:7, a8:8, a9:9, a10:10, a11:11, a12:12, a13:13, a14:14, a15:15)
        }
        _ => {
            return Err(format!(
                "native F64 entry arity {arity} exceeds the host ABI"
            ));
        }
    }
    Ok(())
}

fn load_hybrid_manifest(
    application: &ApplicationManifest,
    bundle_root: &Path,
) -> Result<HybridManifest, String> {
    let hybrid_bytes = std::fs::read(bundle_root.join(&application.hybrid_manifest.path))
        .map_err(|error| format!("cannot read hybrid manifest: {error}"))?;
    let hybrid_value = ogma_bytecode::parse_json_strict(&hybrid_bytes)
        .map_err(|error| format!("hybrid manifest is not strict JSON: {error}"))?;
    let hybrid: HybridManifest = serde_json::from_value(hybrid_value)
        .map_err(|error| format!("cannot parse hybrid manifest schema: {error}"))?;
    hybrid
        .validate_contract()
        .map_err(|error| format!("hybrid manifest contract failed: {error:#}"))?;
    hybrid
        .validate_artifacts(bundle_root)
        .map_err(|error| format!("hybrid artifacts failed verification: {error:#}"))?;
    let host_target = current_target_triple();
    if application.target_triple != host_target {
        return Err(format!(
            "application bundle target {:?} does not match the running host target {:?}",
            application.target_triple, host_target
        ));
    }
    match application.execution_profile.as_str() {
        "interpreter_only" if hybrid.target.triple == "portable" => {}
        "hybrid_candidate" if hybrid.target.triple == application.target_triple => {}
        "interpreter_only" => {
            return Err(format!(
                "interpreter-only application must use the portable Hybrid Manifest target, got {:?}",
                hybrid.target.triple
            ));
        }
        "hybrid_candidate" => {
            return Err(format!(
                "hybrid-candidate application target {:?} differs from Hybrid Manifest target {:?}",
                application.target_triple, hybrid.target.triple
            ));
        }
        profile => {
            return Err(format!(
                "unsupported application execution profile {profile:?}"
            ));
        }
    }
    Ok(hybrid)
}

/// Verifies that the custom Rust initializer registered exactly the modules and
/// Native Providers selected by the immutable build manifest, before application code runs.
fn validate_application_host_bindings(
    context: &mut Context<'_>,
    hybrid: &HybridManifest,
    bindings: &ApplicationHostBindings,
) -> Result<(), String> {
    let expected_modules = &hybrid.module_graph.included_modules;
    let registered_module_count = context.exported_modules().len();
    if registered_module_count != expected_modules.len() {
        return Err(format!(
            "application host registered {} static Host Modules, but the verified build plan requires {}",
            registered_module_count,
            expected_modules.len()
        ));
    }

    for expected in expected_modules {
        if expected.kind != HostModuleKind::Host {
            return Err(format!(
                "Node compatibility module {:?} has no executable Node adapter in this host profile",
                expected.specifier
            ));
        }
        let (actual_version, actual_exports, actual_type_count, actual_requires_capabilities) = {
            let actual = context
                .exported_modules()
                .iter()
                .copied()
                .find(|module| module.specifier == expected.specifier)
                .ok_or_else(|| {
                    format!(
                        "required Host Module {:?}@{} was not statically registered",
                        expected.specifier, expected.version
                    )
                })?;
            (
                actual.version.to_owned(),
                actual
                    .functions
                    .iter()
                    .map(|function| function.name.to_owned())
                    .collect::<std::collections::BTreeSet<_>>(),
                actual.types.len(),
                actual.required_capabilities != 0
                    || actual
                        .functions
                        .iter()
                        .any(|function| function.required_capabilities != 0),
            )
        };
        if actual_version != expected.version {
            return Err(format!(
                "Host Module {:?} version mismatch: build plan requires {}, host registered {}",
                expected.specifier, expected.version, actual_version
            ));
        }
        if actual_exports != expected.exports || actual_type_count != 0 {
            return Err(format!(
                "Host Module {:?} export table is not representable by the current runtime shim: expected function exports {:?}, registered functions {:?}, registered types {}",
                expected.specifier, expected.exports, actual_exports, actual_type_count
            ));
        }
        if !expected.required_capabilities.is_empty() || actual_requires_capabilities {
            return Err(format!(
                "Host Module {:?} requires capabilities, but this bundle has no versioned capability-ID-to-ABI-bit mapping; refusing to broaden permissions",
                expected.specifier
            ));
        }
        context
            .install_export_module_bindings(&expected.specifier)
            .map_err(|error| {
                format!(
                    "cannot install verified Host Module {:?} bindings: {error}",
                    expected.specifier
                )
            })?;
    }

    let expected_plan = hybrid.module_graph.native_provider_plan.as_ref();
    let registry = bindings.native_providers();
    let expected_provider_ids = expected_plan
        .into_iter()
        .flat_map(|plan| plan.providers.iter())
        .map(|provider| provider.provider_id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let actual_provider_ids = registry
        .providers()
        .map(|provider| provider.provider_id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    if actual_provider_ids != expected_provider_ids {
        return Err(format!(
            "application Native Provider registry differs from the verified Cargo plan: expected {:?}, registered {:?}",
            expected_provider_ids, actual_provider_ids
        ));
    }

    if let Some(plan) = expected_plan {
        let runtime_abi = OgmaAbiVersion::current();
        if plan.target_triple != current_target_triple()
            || plan.runtime_abi_major != runtime_abi.major
            || plan.runtime_abi_minor > runtime_abi.minor
        {
            return Err(
                "Native Provider build plan target or Runtime ABI does not match this host"
                    .to_owned(),
            );
        }
        let host_registry = context.host_function_registry();
        for expected in &plan.providers {
            let descriptor = registry
                .providers()
                .find(|descriptor| descriptor.provider_id == expected.provider_id)
                .ok_or_else(|| {
                    format!(
                        "Native Provider {:?} has no registered descriptor",
                        expected.provider_id
                    )
                })?;
            if descriptor.version != expected.version
                || descriptor.abi_major != expected.abi_major
                || descriptor.minimum_abi_minor != expected.minimum_abi_minor
                || descriptor.maximum_abi_minor != expected.maximum_abi_minor
                || descriptor.supported_targets != expected.supported_targets
                || descriptor.provides != expected.provides
                || descriptor.requires != expected.requires
                || descriptor.cargo_package_id != expected.cargo_package_id
                || descriptor.cargo_target_name != expected.cargo_target_name
                || descriptor.required_cargo_features != expected.required_cargo_features
                || !descriptor.supported_targets.contains(&plan.target_triple)
            {
                return Err(format!(
                    "Native Provider {:?} descriptor differs from its target-filtered Cargo plan",
                    expected.provider_id
                ));
            }
            if !registry.has_provider_implementation(&expected.provider_id) {
                return Err(format!(
                    "Native Provider {:?} has a descriptor but no concrete Rust implementation",
                    expected.provider_id
                ));
            }
        }
        for mapping in &plan.requirement_mappings {
            registry
                .service_slots(
                    &host_registry,
                    &mapping.provider_id,
                    &mapping.requirement_id,
                )
                .map_err(|error| {
                    format!(
                        "Native Provider {:?} has not bound required service {:?} to this Context's Host Function registry: {error:?}",
                        mapping.provider_id, mapping.requirement_id
                    )
                })?;
        }
    }
    Ok(())
}

fn load_native_application(
    application: &ApplicationManifest,
    hybrid: &HybridManifest,
    bundle_root: &Path,
) -> Result<Option<NativeApplicationLibrary>, String> {
    let _ = hybrid;
    if application.execution_profile == "interpreter_only" {
        return Ok(None);
    }
    if application.execution_profile != "hybrid_candidate" {
        return Err(format!(
            "unsupported application profile {:?}",
            application.execution_profile
        ));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if hybrid.target.triple != current_target_triple()
            || hybrid.target.support_status != "host-proof-only"
        {
            return Err(
                "native hybrid target does not match the experimental host-proof target".to_owned(),
            );
        }
        NativeApplicationLibrary::load(bundle_root, hybrid).map(Some)
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = bundle_root;
        Err("hybrid-candidate execution is restricted to x86_64-unknown-linux-gnu".to_owned())
    }
}

/// Starts the application passed to this process as a manifest path or run plus a path.
///
/// This is the generic empty-bootstrap entrypoint used by the bundled default host.
pub fn run() -> i32 {
    run_with_initializer(|_context| Ok(ApplicationHostBindings::default()))
}

/// Starts an application after running a statically linked host initializer.
///
/// Application-specific host binaries should call this function from their
/// main entrypoint, register their static Host Modules into the supplied Context,
/// bind selected Native Provider services to that Context's Host Function registry,
/// and return the Provider registry in ApplicationHostBindings.
/// The initializer runs after the bundle and any linked native library have
/// been validated and native entries registered, but before the application
/// OGMB is loaded or evaluated.
///
/// ApplicationHostBindings is retained until the Runtime Context has been dropped.
/// It owns Provider service objects and slot bindings that callbacks may borrow
/// throughout application execution.
///
/// The initializer executes on the Runtime owner thread. It must use the
/// supplied Context and its existing HostFunctionRegistry; it must not create
/// a second Runtime for application callbacks.
///
/// Returns the stable process exit code; binary entrypoints should pass it to
/// std::process::exit.
pub fn run_with_initializer<F>(initialize: F) -> i32
where
    F: for<'runtime> FnOnce(&mut Context<'runtime>) -> Result<ApplicationHostBindings, String>,
{
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    let manifest_path = match first.as_deref() {
        Some(value)
            if value == std::ffi::OsStr::new("--help") || value == std::ffi::OsStr::new("-h") =>
        {
            println!("Ogma application host\n\nUSAGE:\n  ogma-host run <application.ogma.json>");
            return 0;
        }
        Some(value) if value == std::ffi::OsStr::new("--target-triple") => {
            println!("{}", current_target_triple());
            return 0;
        }
        Some(value) if value == std::ffi::OsStr::new("--runtime-abi-json") => {
            let abi = OgmaAbiVersion::current();
            println!(
                "{}",
                serde_json::json!({
                    "major": abi.major,
                    "minimum_minor": abi.minor,
                    "patch": abi.patch,
                    "feature_bits": abi.features,
                })
            );
            return 0;
        }
        Some(value) if value == std::ffi::OsStr::new("run") => arguments.next(),
        Some(value) => Some(value.to_os_string()),
        None => None,
    };
    if arguments.next().is_some() || manifest_path.is_none() {
        eprintln!("usage: ogma-host run <application.ogma.json>");
        return 2;
    }
    let manifest_path = PathBuf::from(manifest_path.expect("checked above"));
    let artifact_path = match resolve_application_entrypoint(&manifest_path) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error}");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    let bundle_root = match manifest_path
        .canonicalize()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    {
        Some(path) => path,
        None => {
            eprintln!("cannot resolve application bundle root");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    let application_bytes = match std::fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("cannot read application manifest: {error}");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    let application = match ApplicationManifest::from_json_strict(&application_bytes) {
        Ok(application) => application,
        Err(error) => {
            eprintln!("cannot parse strict application manifest: {error}");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    if let Err(error) = application.validate_bundle(&bundle_root) {
        eprintln!("application bundle validation failed before host initialization: {error}");
        return cli::EXIT_ARTIFACT.into();
    }
    let hybrid = match load_hybrid_manifest(&application, &bundle_root) {
        Ok(hybrid) => hybrid,
        Err(error) => {
            eprintln!("{error}");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    let native_library = match load_native_application(&application, &hybrid, &bundle_root) {
        Ok(library) => library,
        Err(error) => {
            eprintln!("{error}");
            return cli::EXIT_ARTIFACT.into();
        }
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let native_invocations = native_library
        .as_ref()
        .map(NativeApplicationLibrary::invocation_counter);
    let runner_result = runner::run_artifact_with_initializer(
        &artifact_path,
        &runner::RunOptions::default(),
        move |context| {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            let native_guard = {
                if let Some(library) = native_library {
                    library.register(context)?;
                    Some(library)
                } else {
                    None
                }
            };
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            let native_guard = native_library;

            let application_bindings = initialize(context)?;
            validate_application_host_bindings(context, &hybrid, &application_bindings)?;
            Ok((native_guard, application_bindings))
        },
    );
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        println!(
            "OGMA_NATIVE_DISPATCHES={}",
            native_invocations
                .as_ref()
                .map_or(0, |counter| counter.load(Ordering::Relaxed))
        );
    }
    match runner_result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{}", error.message);
            error.exit_code.into()
        }
    }
}

#[cfg(test)]
mod native_f64_signature_tests {
    use super::{NativeF64PollingAbi, parse_native_f64_signature};

    #[test]
    fn parses_legacy_and_safepoint_aware_native_entry_signatures() {
        assert_eq!(
            parse_native_f64_signature("ogma.native-f64:args=2:return=f64:work=16.v1"),
            Ok((2, 16, NativeF64PollingAbi::OneShot))
        );
        assert_eq!(
            parse_native_f64_signature("ogma.native-f64-poll:args=3:return=f64:max_poll=4.v1"),
            Ok((3, 4, NativeF64PollingAbi::PollingV1))
        );
        assert_eq!(
            parse_native_f64_signature(
                "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=29:safepoints=4,7,29.v2"
            ),
            Ok((
                3,
                4,
                NativeF64PollingAbi::DebugPollingV2 {
                    entry_safepoint_id: 29,
                    safepoint_ids: vec![4, 7, 29],
                }
            ))
        );
    }

    #[test]
    fn rejects_malformed_polling_signatures_and_unknown_fields() {
        for signature in [
            "ogma.native-f64-poll:args=3:return=f64:work=4.v1",
            "ogma.native-f64:args=2:return=f64:max_poll=4.v1",
            "ogma.native-f64-poll:args=3:return=f64:max_poll=0.v1",
            "ogma.native-f64-poll:args=-1:return=f64:max_poll=4.v1",
            "ogma.native-f64-poll:args=3:return=f32:max_poll=4.v1",
            "ogma.native-f64-poll:args=3:return=f64:max_poll=4:extra=true.v1",
            "ogma.native-f64-poll:args=3:return=f64:max_poll=4.v0",
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=0:safepoints=0,4,3.v2",
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=2:safepoints=0,3.v2",
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=0:safepoints=0,,3.v2",
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=0:safepoints=0,3:extra=true.v2",
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=0:safepoints=0,3.v1",
        ] {
            assert!(
                parse_native_f64_signature(signature).is_err(),
                "malformed or cross-version signature must fail closed: {signature}"
            );
        }
    }
}
