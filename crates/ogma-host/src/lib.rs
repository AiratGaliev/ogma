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

use ogma_embedding::OgmaAbiVersion;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use ogma_embedding::{Context, NativeF64FunctionDescriptor};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use ogma_hybrid_artifacts::{HybridManifest, PrimaryExecutionPath};
use ogma_packaging::ApplicationManifest;
use serde_json::Value;
use std::path::{Path, PathBuf};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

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
    let manifest: ApplicationManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("application manifest is invalid JSON/schema: {error}"))?;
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

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
struct NativeApplicationLibrary;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct NativeEntryRegistration {
    function_id: String,
    function_name: String,
    symbol: String,
    argument_count: usize,
    work_units: u64,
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
            let (argument_count, work_units) = parse_native_f64_signature(signature)?;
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
                Arc::clone(&self.invocations),
            )?;
        }
        Ok(())
    }
}

#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
fn parse_native_f64_signature(signature: &str) -> Result<(usize, u64), String> {
    let versioned_body = signature
        .strip_suffix(".v1")
        .ok_or_else(|| format!("unsupported native entry signature version {signature:?}"))?;
    let body = versioned_body
        .strip_prefix("ogma.native-f64:")
        .ok_or_else(|| format!("unsupported native entry signature namespace {signature:?}"))?;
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
        .and_then(|field| field.strip_prefix("work="))
        .ok_or_else(|| format!("native entry signature {signature:?} is missing its work bound"))?
        .parse::<u64>()
        .map_err(|_| format!("native entry signature {signature:?} has an invalid work bound"))?;
    if fields.next().is_some() {
        return Err(format!(
            "native entry signature {signature:?} contains unknown fields"
        ));
    }
    Ok((argument_count, work_units))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn register_native_f64_entry(
    context: &Context,
    library: &libloading::Library,
    descriptor: NativeF64FunctionDescriptor,
    symbol: &str,
    arity: usize,
    invocations: Arc<AtomicUsize>,
) -> Result<(), String> {
    macro_rules! register {
        ($($argument:ident : $index:tt),*) => {{
            let entry: unsafe extern "C" fn($($argument: f64),*) -> f64 = unsafe {
                *library
                    .get::<unsafe extern "C" fn($($argument: f64),*) -> f64>(symbol.as_bytes())
                    .map_err(|error| format!("native symbol {symbol:?} is not exported: {error}"))?
            };
            let invocation_counter = Arc::clone(&invocations);
            context.register_native_f64_function(descriptor, move |arguments| {
                let _ = &arguments;
                invocation_counter.fetch_add(1, Ordering::Relaxed);
                // SAFETY: VM dispatch checks exact arity and Number values before callback;
                // the loaded function pointer is kept mapped by NativeApplicationLibrary.
                unsafe { entry($(arguments[$index]),*) }
            }).map_err(|error| format!("cannot register native F64 entry {symbol:?}: {error:?}"))?;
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

fn load_native_application(
    application_manifest_path: &Path,
    bundle_root: &Path,
) -> Result<Option<NativeApplicationLibrary>, String> {
    let application_bytes = std::fs::read(application_manifest_path)
        .map_err(|error| format!("cannot read application manifest: {error}"))?;
    let application: ApplicationManifest = serde_json::from_slice(&application_bytes)
        .map_err(|error| format!("cannot parse application manifest: {error}"))?;
    application.validate_bundle(bundle_root).map_err(|error| {
        format!("application bundle validation failed before native loading: {error}")
    })?;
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
        let hybrid_bytes = std::fs::read(bundle_root.join(&application.hybrid_manifest.path))
            .map_err(|error| format!("cannot read hybrid manifest: {error}"))?;
        let hybrid: HybridManifest = serde_json::from_slice(&hybrid_bytes)
            .map_err(|error| format!("cannot parse hybrid manifest: {error}"))?;
        hybrid
            .validate_contract()
            .map_err(|error| format!("hybrid manifest contract failed: {error:#}"))?;
        hybrid
            .validate_artifacts(bundle_root)
            .map_err(|error| format!("hybrid artifacts failed verification: {error:#}"))?;
        if hybrid.target.triple != current_target_triple()
            || hybrid.target.support_status != "host-proof-only"
        {
            return Err(
                "native hybrid target does not match the experimental host-proof target".to_owned(),
            );
        }
        return NativeApplicationLibrary::load(bundle_root, &hybrid).map(Some);
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = bundle_root;
        Err("hybrid-candidate execution is restricted to x86_64-unknown-linux-gnu".to_owned())
    }
}

/// Starts the application passed to this process as a manifest path or run plus a path.
///
/// Returns the stable process exit code; binary entrypoints should pass it to std::process::exit.
pub fn run() -> i32 {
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
    let native_library = match load_native_application(&manifest_path, &bundle_root) {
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
            {
                if let Some(library) = native_library {
                    library.register(context)?;
                    Ok(Some(library))
                } else {
                    Ok(None)
                }
            }
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            {
                let _ = context;
                Ok(native_library)
            }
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
