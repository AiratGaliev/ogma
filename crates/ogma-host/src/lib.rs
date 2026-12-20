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
use ogma_packaging::ApplicationManifest;
use serde_json::Value;
use std::path::{Path, PathBuf};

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
    match runner::run_artifact(&artifact_path, &runner::RunOptions::default()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{}", error.message);
            error.exit_code.into()
        }
    }
}
