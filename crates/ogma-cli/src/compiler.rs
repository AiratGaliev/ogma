//! Source-to-OGMB compilation through the production frontend/compiler.

use crate::artifact::{
    ArtifactEntry, ModuleDescriptorData, SourceInfo, UnitManifest, sha256, sidecar_path, source_id,
    source_relative_path, source_uri, write_compilation_unit, write_generated_rust,
};
use crate::module_source::compile_dependency_graph;
use crate::rust_codegen::{
    ArtifactModule, render as render_rust_module, rust_source_path, validate_output,
};
use ogma_compiler::{CompileFailure, compile};
#[cfg(feature = "cranelift-candidate")]
use ogma_cranelift_candidate::{NativeCompilationDecision, NativeObject};
use ogma_frontend::{
    DiagnosticSeverity, ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse,
    parse_typescript,
};
use ogma_node_compat::NodePackageResolver;
use oxc_allocator::Allocator;
#[cfg(feature = "cranelift-candidate")]
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SourceGoal {
    Script,
    Module,
}

/// Additional build artifact emitted by the existing compiler pipeline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum EmitFormat {
    #[default]
    Ogmb,
    Rust,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SourceLanguage {
    JavaScript,
    TypeScript,
    TypeScriptJsx,
}

pub(crate) struct CompileOptions {
    pub(crate) source: PathBuf,
    pub(crate) output: PathBuf,
    pub(crate) goal: SourceGoal,
    pub(crate) language: SourceLanguage,
    pub(crate) emit: EmitFormat,
    pub(crate) node_package_resolver: Option<NodePackageResolver>,
    /// Feature-filtered static Host Module catalogue selected by OGM-68.
    pub(crate) host_modules: Vec<ogma_hybrid_artifacts::HostModuleDefinition>,
    /// Optional native object output directory. None means portable-only compilation.
    pub(crate) native_output_directory: Option<PathBuf>,
}

pub(crate) struct CompileSummary {
    pub(crate) output: PathBuf,
    pub(crate) rust_sources: Vec<PathBuf>,
    pub(crate) function_count: usize,
    pub(crate) module: bool,
    /// Native candidates accepted by the strict experimental Cranelift candidate F64 profile.
    #[cfg(feature = "cranelift-candidate")]
    pub(crate) native_objects: Vec<NativeObject>,
    /// Stable native lowering fallback reasons keyed by canonical Core IR function id.
    #[cfg(feature = "cranelift-candidate")]
    pub(crate) native_fallback_reasons: BTreeMap<String, Vec<String>>,
}

pub(crate) fn compile_file(options: CompileOptions) -> Result<CompileSummary, String> {
    if options.output.extension().and_then(|value| value.to_str()) != Some("ogmb") {
        return Err("compile output must use the .ogmb extension".to_owned());
    }
    let source_path = fs::canonicalize(&options.source).map_err(|error| {
        format!(
            "cannot resolve source {}: {error}",
            options.source.display()
        )
    })?;
    let metadata = fs::metadata(&source_path)
        .map_err(|error| format!("cannot inspect source {}: {error}", source_path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "source {} is not a regular file",
            source_path.display()
        ));
    }
    if metadata.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "source exceeds the {}-byte CLI source limit",
            MAX_SOURCE_BYTES
        ));
    }
    let source_text = fs::read_to_string(&source_path).map_err(|error| {
        format!(
            "cannot read UTF-8 source {}: {error}",
            source_path.display()
        )
    })?;
    let source_parent = source_path
        .parent()
        .ok_or_else(|| format!("source {} has no parent directory", source_path.display()))?;
    let source_root = if let Some(resolver) = &options.node_package_resolver {
        resolver.package_graph().project_root().to_path_buf()
    } else {
        fs::canonicalize(source_parent).map_err(|error| {
            format!(
                "cannot resolve source root {}: {error}",
                source_parent.display()
            )
        })?
    };
    if !source_path.starts_with(&source_root) {
        return Err(format!(
            "source {} is outside the selected package graph root {}",
            source_path.display(),
            source_root.display()
        ));
    }
    let source_id = source_id(&source_root, &source_path)?;
    let uri = source_uri(&source_id, &source_path);
    let source = SourceFile::new(source_id.clone(), uri, None, source_text)
        .map_err(|error| format!("invalid source {}: {error}", source_path.display()))?;
    let allocator = Allocator::default();
    let parse_options = ParseRequestOptions {
        goal: match options.goal {
            SourceGoal::Script => ParseGoal::Script,
            SourceGoal::Module => ParseGoal::Module,
        },
        mode: ParseMode::Sloppy,
    };
    let parsed_result = match options.language {
        SourceLanguage::JavaScript => parse(&allocator, &source, parse_options),
        SourceLanguage::TypeScript => parse_typescript(&allocator, &source, parse_options, false),
        SourceLanguage::TypeScriptJsx => parse_typescript(&allocator, &source, parse_options, true),
    };
    let parsed = parsed_result
        .map_err(|failure| render_parse_failure(&source_path.display().to_string(), &failure))?;

    for diagnostic in parsed
        .diagnostics
        .iter()
        .filter(|item| item.severity == DiagnosticSeverity::Warning)
    {
        eprintln!(
            "{}: warning{}: {}",
            source_path.display(),
            diagnostic
                .code
                .as_deref()
                .map(|code| format!("[{code}]"))
                .unwrap_or_default(),
            diagnostic.message
        );
        if let Some(help) = &diagnostic.help {
            eprintln!("  help: {help}");
        }
    }

    // Run the production frontend/compiler once. The very same canonical Core IR documents
    // feed both OGMB and Cranelift; native rejection always retains the corresponding OGMB.
    let core_ir = compile(&parsed)
        .map_err(|failure| render_compile_failure(&source_path.display().to_string(), failure))?;
    let compiled = core_ir
        .emit_bytecode()
        .map_err(|failure| render_compile_failure(&source_path.display().to_string(), failure))?;
    #[cfg(feature = "cranelift-candidate")]
    let (native_objects, native_fallback_reasons) = {
        let mut native_objects = Vec::new();
        let mut native_fallback_reasons = BTreeMap::new();
        if let Some(native_output_directory) = &options.native_output_directory {
            fs::create_dir_all(native_output_directory).map_err(|error| {
                format!(
                    "cannot create native object output directory {}: {error}",
                    native_output_directory.display()
                )
            })?;
            for document in &core_ir.functions {
                match ogma_cranelift_candidate::compile_function(document, native_output_directory)
                    .map_err(|error| {
                        format!(
                            "cannot run experimental Cranelift candidate lowering for function {:?}: {error:#}",
                            document.function.id
                        )
                    })? {
                    NativeCompilationDecision::Native(native) => native_objects.push(native),
                    NativeCompilationDecision::PortableFallback { reasons } => {
                        native_fallback_reasons.insert(document.function.id.clone(), reasons);
                    }
                }
            }
        }
        (native_objects, native_fallback_reasons)
    };
    #[cfg(not(feature = "cranelift-candidate"))]
    if options.native_output_directory.is_some() {
        return Err(
            "native object output requires rebuilding ogma-cli with --features cranelift-candidate"
                .to_owned(),
        );
    }
    let module_descriptor = compiled.module.as_ref();
    let module = module_descriptor.map(ModuleDescriptorData::from);
    if (options.goal == SourceGoal::Module) != module.is_some() {
        return Err(
            "compiler returned module metadata inconsistent with the requested source goal"
                .to_owned(),
        );
    }
    if module_descriptor.is_none() && !options.host_modules.is_empty() {
        return Err(
            "static Host Modules can only be linked into a Module-goal application entry"
                .to_owned(),
        );
    }
    let (dependency_modules, resolved_requests) = if let Some(descriptor) = module_descriptor {
        let graph = compile_dependency_graph(
            &source_root,
            &source_path,
            &descriptor.id,
            &descriptor.requests,
            options.node_package_resolver.as_ref(),
            &options.host_modules,
        )?;
        (graph.modules, graph.resolved_requests)
    } else {
        (Vec::new(), Vec::new())
    };
    let entry_id = module
        .as_ref()
        .map(|descriptor| descriptor.entry_function.as_str());
    let entry = compiled
        .functions
        .iter()
        .find(|function| entry_id.map_or(function.name == "<program>", |id| function.id == id))
        .ok_or_else(|| "compiler output does not contain the Program entry function".to_owned())?;
    let entry_bytes = entry.artifact.bytes.clone();

    let mut entries = Vec::with_capacity(compiled.functions.len());
    let mut helpers = Vec::new();
    for function in &compiled.functions {
        if function.id == entry.id {
            entries.push(ArtifactEntry {
                id: function.id.clone(),
                name: function.name.clone(),
                file: None,
            });
        } else {
            let file = format!("functions/{}.ogmb", sha256(function.id.as_bytes()));
            let descriptor = ArtifactEntry {
                id: function.id.clone(),
                name: function.name.clone(),
                file: Some(file),
            };
            helpers.push((descriptor.clone(), function.artifact.bytes.clone()));
            entries.push(descriptor);
        }
    }

    let mut dependency_data = Vec::with_capacity(dependency_modules.len());
    let mut all_helpers = helpers;
    let dependency_function_count = dependency_modules
        .iter()
        .map(|dependency| dependency.data.functions.len())
        .sum::<usize>();
    for dependency in dependency_modules {
        all_helpers.extend(dependency.artifacts);
        dependency_data.push(dependency.data);
    }

    let manifest = UnitManifest {
        schema: "ogma.cli-unit".to_owned(),
        version: "1.0".to_owned(),
        source: SourceInfo {
            path: source_relative_path(&source_root, &source_path)?,
            id: source_id,
            sha256: source.content_sha256().to_owned(),
        },
        entry_function: entry.id.clone(),
        entry_sha256: sha256(&entry_bytes),
        module,
        functions: entries,
        dependencies: dependency_data,
        resolved_requests,
    };
    let output = absolute_output_path(&options.output)?;
    let mut rust_modules = Vec::new();
    if options.emit == EmitFormat::Rust {
        let sidecar = sidecar_path(&output);
        let entry = manifest
            .functions
            .iter()
            .find(|function| function.file.is_none())
            .ok_or_else(|| "compilation-unit has no root function for Rust emission".to_owned())?;
        rust_modules.push(ArtifactModule {
            artifact_path: output.clone(),
            source_id: manifest.source.id.clone(),
            module_id: manifest.module.as_ref().map(|module| module.id.clone()),
            function_id: entry.id.clone(),
            function_name: entry.name.clone(),
        });
        for function in manifest
            .functions
            .iter()
            .filter(|function| function.file.is_some())
        {
            let file = function.file.as_deref().expect("filtered helper path");
            rust_modules.push(ArtifactModule {
                artifact_path: sidecar.join(file),
                source_id: manifest.source.id.clone(),
                module_id: manifest.module.as_ref().map(|module| module.id.clone()),
                function_id: function.id.clone(),
                function_name: function.name.clone(),
            });
        }
        for dependency in &manifest.dependencies {
            for function in &dependency.functions {
                let file = function.file.as_deref().ok_or_else(|| {
                    format!(
                        "dependency function {:?} has no canonical OGMB sidecar path",
                        function.id
                    )
                })?;
                rust_modules.push(ArtifactModule {
                    artifact_path: sidecar.join(file),
                    source_id: dependency.source.id.clone(),
                    module_id: Some(dependency.descriptor.id.clone()),
                    function_id: function.id.clone(),
                    function_name: function.name.clone(),
                });
            }
        }
        for module in &rust_modules {
            validate_output(module)?;
        }
    }

    write_compilation_unit(&output, &entry_bytes, &all_helpers, &manifest)?;
    let mut rust_sources = Vec::with_capacity(rust_modules.len());
    for module in &rust_modules {
        let rust_path = rust_source_path(&module.artifact_path);
        let source = render_rust_module(module)?;
        write_generated_rust(&rust_path, &source)?;
        rust_sources.push(rust_path);
    }
    Ok(CompileSummary {
        output,
        rust_sources,
        function_count: compiled.functions.len() + dependency_function_count,
        module: manifest.module.is_some(),
        #[cfg(feature = "cranelift-candidate")]
        native_objects,
        #[cfg(feature = "cranelift-candidate")]
        native_fallback_reasons,
    })
}

fn absolute_output_path(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create output directory {}: {error}",
            parent.display()
        )
    })?;
    let parent = fs::canonicalize(parent).map_err(|error| {
        format!(
            "cannot resolve output directory {}: {error}",
            parent.display()
        )
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| "output path must name a file".to_owned())?;
    Ok(parent.join(name))
}

fn render_parse_failure(source_label: &str, failure: &ogma_frontend::ParseFailure) -> String {
    let mut output = Vec::new();
    for diagnostic in &failure.diagnostics {
        let code = diagnostic
            .code
            .as_deref()
            .map(|value| format!("[{value}]"))
            .unwrap_or_default();
        let primary = diagnostic
            .labels
            .iter()
            .find(|label| label.primary)
            .or_else(|| diagnostic.labels.first());
        if let Some(label) = primary {
            let start = label.span.start;
            output.push(format!(
                "{}:{}:{}: error{}: {}",
                source_label,
                start.line,
                start.column_utf16 + 1,
                code,
                diagnostic.message
            ));
            if let Some(message) = &label.message {
                output.push(format!("  {message}"));
            }
        } else {
            output.push(format!(
                "{}: error{}: {}",
                source_label, code, diagnostic.message
            ));
        }
        if let Some(help) = &diagnostic.help {
            output.push(format!("  help: {help}"));
        }
        if let Some(note) = &diagnostic.note {
            output.push(format!("  note: {note}"));
        }
    }
    if output.is_empty() {
        format!(
            "{}: source parsing failed ({:?})",
            source_label, failure.phase
        )
    } else {
        output.join("\n")
    }
}

pub(crate) fn render_compile_failure(source_label: &str, failure: CompileFailure) -> String {
    match failure {
        CompileFailure::Semantic(diagnostics) => diagnostics
            .into_iter()
            .map(|diagnostic| {
                if let Some(span) = diagnostic.span {
                    format!(
                        "{}:{}:{}: error[{}]: {}",
                        source_label,
                        span.start.line,
                        span.start.column_utf16 + 1,
                        diagnostic.code,
                        diagnostic.message
                    )
                } else {
                    format!(
                        "{}: error[{}]: {}",
                        source_label, diagnostic.code, diagnostic.message
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        CompileFailure::Lowering(diagnostics) => diagnostics
            .into_iter()
            .map(|diagnostic| {
                if let Some(span) = diagnostic.span {
                    format!(
                        "{}:{}:{}: error[{}] in {}: {}",
                        source_label,
                        span.start.line,
                        span.start.column_utf16 + 1,
                        diagnostic.code,
                        diagnostic.function,
                        diagnostic.message
                    )
                } else {
                    format!(
                        "{}: error[{}] in {}: {}",
                        source_label, diagnostic.code, diagnostic.function, diagnostic.message
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        CompileFailure::Bytecode(diagnostics) => diagnostics
            .into_iter()
            .map(|diagnostic| {
                format!(
                    "{}: error[{}] at {}: {}",
                    source_label, diagnostic.code, diagnostic.path, diagnostic.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(all(test, feature = "cranelift-candidate"))]
mod native_codegen_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_NATIVE_TEST: AtomicU64 = AtomicU64::new(1);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ogma-native-codegen-{}-{}",
                std::process::id(),
                NEXT_NATIVE_TEST.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create native codegen test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn production_frontend_core_ir_emits_native_and_portable_fallback_candidates() {
        let directory = TestDirectory::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../benchmarks/backend-codegen/sources/ogm63-source-branch.js");
        let output = directory.0.join("entry.ogmb");
        let native_directory = directory.0.join("native");
        let summary = compile_file(CompileOptions {
            source,
            output,
            goal: SourceGoal::Script,
            language: SourceLanguage::JavaScript,
            emit: EmitFormat::Ogmb,
            node_package_resolver: None,
            host_modules: Vec::new(),
            native_output_directory: Some(native_directory.clone()),
        })
        .expect("compile production frontend and shared Core IR");

        assert!(
            summary
                .native_objects
                .iter()
                .any(|native| native.function_name == "ogm63_source_branch"),
            "the verified pure Number/F64 source branch should be accepted by experimental Cranelift candidate; emitted={:?}; fallback={:?}",
            summary
                .native_objects
                .iter()
                .map(|native| (&native.function_id, &native.function_name))
                .collect::<Vec<_>>(),
            summary.native_fallback_reasons
        );
        let source_branch = summary
            .native_objects
            .iter()
            .find(|native| native.function_name == "ogm63_source_branch")
            .expect("source branch native object was selected");
        assert_eq!(
            source_branch.safepoint_ids,
            vec![1, 3, 4, 5],
            "constant-folded branch polls only its active entry edge; the removed else edge remains in validated source GC metadata but is not an executable native safepoint"
        );
        assert!(
            source_branch
                .safepoint_ids
                .contains(&source_branch.entry_safepoint_id)
        );
        assert!(
            source_branch
                .safepoint_ids
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );

        let artifact_bytes =
            crate::artifact::read_artifact(&summary.output).expect("read portable branch OGMB");
        let unit = crate::artifact::read_unit(&summary.output, &artifact_bytes)
            .expect("read portable branch compilation unit")
            .expect("compiler emitted a compilation-unit sidecar");
        let portable_branch = unit
            .manifest
            .functions
            .iter()
            .find(|function| function.name == "ogm63_source_branch")
            .expect("portable OGMB manifest contains the source-derived native branch");
        assert_eq!(
            source_branch.function_id, portable_branch.id,
            "native entry registration must use the exact module-local OGMB Function ID"
        );
        assert!(
            summary.native_fallback_reasons.contains_key(
                &summary
                    .native_fallback_reasons
                    .keys()
                    .find(|id| {
                        summary.native_fallback_reasons[*id]
                            .iter()
                            .any(|reason| reason.starts_with("native."))
                    })
                    .expect("at least one explicit fallback function")
                    .clone()
            ),
            "unsupported source functions must retain explicit fallback diagnostics"
        );
        assert!(
            summary.native_objects.iter().all(|native| {
                native_directory
                    .join(
                        Path::new(&native.relative_path)
                            .file_name()
                            .expect("native object file name"),
                    )
                    .is_file()
            }),
            "every emitted native object must exist in the compile output"
        );
        assert!(
            summary.output.is_file(),
            "the exact same Core IR must also produce the portable OGMB artifact"
        );
    }

    #[test]
    fn portable_compile_does_not_emit_or_link_native_backend_artifacts() {
        let directory = TestDirectory::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../benchmarks/backend-codegen/sources/ogm63-source-branch.js");
        let output = directory.0.join("entry.ogmb");
        let summary = compile_file(CompileOptions {
            source,
            output,
            goal: SourceGoal::Script,
            language: SourceLanguage::JavaScript,
            emit: EmitFormat::Ogmb,
            node_package_resolver: None,
            host_modules: Vec::new(),
            native_output_directory: None,
        })
        .expect("portable compilation");
        assert!(summary.native_objects.is_empty());
        assert!(summary.native_fallback_reasons.is_empty());
    }
}
