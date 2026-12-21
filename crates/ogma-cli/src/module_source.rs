//! Bounded filesystem module-source resolver used during M1 compilation.

use crate::artifact::{
    ArtifactEntry, DependencyModuleData, ModuleDescriptorData, ResolvedModuleRequest, SourceInfo,
    sha256, source_id, source_relative_path, source_uri,
};
use crate::compiler::render_compile_failure;
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::export_module_binding_global_name;
use ogma_frontend::{ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse};
use ogma_hybrid_artifacts::{HostModuleDefinition, HostModuleKind};
use ogma_node_compat::{ModuleFormat, NodePackageResolver, ResolutionMode};
use oxc_allocator::Allocator;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_MODULES: usize = 256;
const MAX_MODULE_GRAPH_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct CompiledDependencyModule {
    pub(crate) data: DependencyModuleData,
    pub(crate) artifacts: Vec<(ArtifactEntry, Vec<u8>)>,
}

pub(crate) struct CompiledDependencyGraph {
    pub(crate) modules: Vec<CompiledDependencyModule>,
    pub(crate) resolved_requests: Vec<ResolvedModuleRequest>,
}

/// Compiles the static dependency graph of one Module-goal entry source.
///
/// Relative imports use the bounded local-file resolver. Bare package and
/// package-import specifiers require an explicitly supplied OGM-59 resolver
/// backed by the exact pnpm-lockfile-authorized isolated package graph.
pub(crate) fn compile_dependency_graph(
    source_root: &Path,
    entry_path: &Path,
    entry_id: &str,
    requests: &[String],
    package_resolver: Option<&NodePackageResolver>,
    host_modules: &[HostModuleDefinition],
) -> Result<CompiledDependencyGraph, String> {
    let root = fs::canonicalize(source_root).map_err(|error| {
        format!(
            "cannot resolve module source root {}: {error}",
            source_root.display()
        )
    })?;
    if !entry_path.starts_with(&root) {
        return Err(format!(
            "module entry {} is outside the selected source root {}",
            entry_path.display(),
            root.display()
        ));
    }
    let entry_size = fs::metadata(entry_path)
        .map_err(|error| {
            format!(
                "cannot inspect module entry source {}: {error}",
                entry_path.display()
            )
        })?
        .len();
    let mut total_bytes = entry_size;
    if total_bytes > MAX_MODULE_GRAPH_SOURCE_BYTES {
        return Err("module source graph exceeds the 64 MiB CLI source limit".to_owned());
    }

    let mut queue = VecDeque::new();
    for specifier in requests {
        queue.push_back((entry_id.to_owned(), specifier.clone()));
    }
    let mut visited = HashSet::from([entry_id.to_owned()]);
    let mut source_paths = HashMap::from([(entry_id.to_owned(), entry_path.to_path_buf())]);
    let mut modules = Vec::new();
    let mut resolved_requests = Vec::new();

    while let Some((referrer, specifier)) = queue.pop_front() {
        let referrer_path = source_paths.get(&referrer).ok_or_else(|| {
            format!("module graph references unknown referrer identity {referrer:?}")
        })?;
        let host_module = host_modules
            .iter()
            .find(|module| module.specifier == specifier);
        let path = if let Some(module) = host_module {
            if module.kind != HostModuleKind::Host {
                return Err(format!(
                    "Node compatibility module {:?} has no executable adapter in this application host profile",
                    module.specifier
                ));
            }
            host_module_source_path(&root, &module.specifier)
        } else {
            resolve_source(&root, referrer_path, &specifier, package_resolver)?
        };
        let module_id = source_id(&root, &path)?;
        resolved_requests.push(ResolvedModuleRequest {
            referrer: referrer.clone(),
            specifier: specifier.clone(),
            target: module_id.clone(),
        });
        if !visited.insert(module_id.clone()) {
            continue;
        }
        if visited.len() > MAX_MODULES {
            return Err(format!(
                "module graph exceeds the {MAX_MODULES}-module CLI limit"
            ));
        }

        let source_bytes = if let Some(module) = host_module {
            module.exports.iter().fold(0_u64, |total, export_name| {
                total.saturating_add(export_name.len() as u64 + 128)
            })
        } else {
            fs::metadata(&path)
                .map_err(|error| {
                    format!("cannot inspect imported module {}: {error}", path.display())
                })?
                .len()
        };
        total_bytes = total_bytes.saturating_add(source_bytes);
        if total_bytes > MAX_MODULE_GRAPH_SOURCE_BYTES {
            return Err("module source graph exceeds the 64 MiB CLI source limit".to_owned());
        }

        let module = if let Some(module) = host_module {
            compile_host_module(&root, &path, module)?
        } else {
            compile_module(&root, &path)?
        };
        source_paths.insert(module_id.clone(), path.clone());
        for request in &module.data.descriptor.requests {
            queue.push_back((module_id.clone(), request.clone()));
        }
        modules.push(module);
    }
    Ok(CompiledDependencyGraph {
        modules,
        resolved_requests,
    })
}

fn resolve_source(
    root: &Path,
    referrer: &Path,
    specifier: &str,
    package_resolver: Option<&NodePackageResolver>,
) -> Result<PathBuf, String> {
    if let Some(package_resolver) = package_resolver {
        let resolved = package_resolver
            .resolve(referrer, specifier, ResolutionMode::Import)
            .map_err(|error| {
                format!(
                    "cannot resolve ESM import {specifier:?} from {} through the authorized pnpm package graph: {error}",
                    referrer.display()
                )
            })?;
        if resolved.format() != ModuleFormat::EcmaScript {
            return Err(format!(
                "module {specifier:?} resolves to {:?}; only ECMAScript modules can be compiled into portable Ogma artifacts",
                resolved.format()
            ));
        }
        let path = resolved.filename().ok_or_else(|| {
            format!(
                "module {specifier:?} resolved without a filesystem source; Node builtins require an explicit Host Module profile"
            )
        })?;
        if !matches!(
            path.extension().and_then(|value| value.to_str()),
            Some("js" | "mjs")
        ) {
            return Err(format!(
                "module {specifier:?} resolved to unsupported source extension in {}",
                path.display()
            ));
        }
        return Ok(path.to_path_buf());
    }

    if !(specifier.starts_with("./") || specifier.starts_with("../"))
        || specifier.contains('\\')
        || specifier.contains('\0')
    {
        return Err(format!(
            "bare package import {specifier:?} requires pnpm install and a lockfile-authorized isolated node_modules directory; builtins require a Host Module profile"
        ));
    }
    let parent = referrer.parent().ok_or_else(|| {
        format!(
            "referrer module {} has no parent directory",
            referrer.display()
        )
    })?;
    let unresolved = parent.join(specifier);
    let resolved = fs::canonicalize(&unresolved).map_err(|error| {
        format!(
            "cannot resolve module {specifier:?} from {}: {error}",
            referrer.display()
        )
    })?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "module request {specifier:?} resolves outside the entry source directory"
        ));
    }
    if !resolved.is_file() {
        return Err(format!(
            "module request {specifier:?} does not resolve to a regular file"
        ));
    }
    if !matches!(
        resolved.extension().and_then(|value| value.to_str()),
        Some("js" | "mjs")
    ) {
        return Err(format!(
            "M1 module imports must resolve to .js or .mjs files; got {}",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn compile_module(root: &Path, path: &Path) -> Result<CompiledDependencyModule, String> {
    let identity = source_id(root, path)?;
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read UTF-8 module {}: {error}", path.display()))?;
    compile_module_source(root, path, identity, text)
}

fn host_module_source_path(root: &Path, specifier: &str) -> PathBuf {
    root.join("__ogma_host_modules__")
        .join(format!("{}.mjs", sha256(specifier.as_bytes())))
}

fn compile_host_module(
    root: &Path,
    path: &Path,
    module: &HostModuleDefinition,
) -> Result<CompiledDependencyModule, String> {
    if module.exports.is_empty() {
        return Err(format!(
            "Host Module {:?} has no runtime function exports",
            module.specifier
        ));
    }
    let mut text = String::new();
    for (index, export_name) in module.exports.iter().enumerate() {
        if !valid_esm_export_identifier(export_name) {
            return Err(format!(
                "Host Module {:?} export {:?} cannot be represented by the current static ESM shim",
                module.specifier, export_name
            ));
        }
        let binding = export_module_binding_global_name(&module.specifier, export_name);
        text.push_str(&format!(
            "const __ogma_host_export_{index} = globalThis.{binding};\nexport {{ __ogma_host_export_{index} as {export_name} }};\n"
        ));
    }
    let identity = source_id(root, path)?;
    compile_module_source(root, path, identity, text)
}

fn valid_esm_export_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == '$' || first.is_ascii_alphabetic())
        && chars.all(|character| {
            character == '_' || character == '$' || character.is_ascii_alphanumeric()
        })
        && !matches!(
            value,
            "await"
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
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "function"
                | "if"
                | "import"
                | "in"
                | "instanceof"
                | "let"
                | "new"
                | "null"
                | "return"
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
        )
}

fn compile_module_source(
    root: &Path,
    path: &Path,
    identity: String,
    text: String,
) -> Result<CompiledDependencyModule, String> {
    let uri = source_uri(&identity, path);
    let source = SourceFile::new(identity.clone(), uri, None, text)
        .map_err(|error| format!("invalid module source {}: {error}", path.display()))?;
    let allocator = Allocator::default();
    let parsed = parse(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
    )
    .map_err(|failure| {
        failure
            .diagnostics
            .into_iter()
            .map(|diagnostic| {
                let code = diagnostic
                    .code
                    .map(|code| format!("[{code}]"))
                    .unwrap_or_default();
                if let Some(label) = diagnostic
                    .labels
                    .iter()
                    .find(|item| item.primary)
                    .or_else(|| diagnostic.labels.first())
                {
                    format!(
                        "{}:{}:{}: error{}: {}",
                        path.display(),
                        label.span.start.line,
                        label.span.start.column_utf16 + 1,
                        code,
                        diagnostic.message
                    )
                } else {
                    format!("{}: error{}: {}", path.display(), code, diagnostic.message)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let compiled = compile_to_bytecode(&parsed)
        .map_err(|failure| render_compile_failure(&path.display().to_string(), failure))?;
    let descriptor = compiled.module.ok_or_else(|| {
        format!(
            "Module-goal compiler did not emit a descriptor for {}",
            path.display()
        )
    })?;

    let mut functions = Vec::with_capacity(compiled.functions.len());
    let mut artifacts = Vec::with_capacity(compiled.functions.len());
    for function in compiled.functions {
        let file = format!(
            "modules/{}/functions/{}.ogmb",
            sha256(identity.as_bytes()),
            sha256(function.id.as_bytes()),
        );
        let entry = ArtifactEntry {
            id: function.id,
            name: function.name,
            file: Some(file),
        };
        artifacts.push((entry.clone(), function.artifact.bytes));
        functions.push(entry);
    }
    if !functions
        .iter()
        .any(|function| function.id == descriptor.entry_function)
    {
        return Err(format!(
            "compiled module {} does not contain its Program entry function",
            path.display()
        ));
    }

    let data = DependencyModuleData {
        source: SourceInfo {
            path: source_relative_path(root, path)?,
            id: identity,
            sha256: source.content_sha256().to_owned(),
        },
        descriptor: ModuleDescriptorData::from(&descriptor),
        functions,
    };
    Ok(CompiledDependencyModule { data, artifacts })
}

#[cfg(test)]
mod host_module_tests {
    use super::*;

    #[test]
    fn static_host_module_wrapper_compiles_to_a_verified_esm_dependency() {
        let root = fs::canonicalize(std::env::temp_dir()).expect("canonical temp directory");
        let module = HostModuleDefinition::host(
            "ogma:test-host-wrapper",
            "1.0.0",
            HashSet::new().into_iter().collect(),
            ["add".to_owned()].into_iter().collect(),
            HashSet::new().into_iter().collect(),
            HashSet::new().into_iter().collect(),
            HashSet::new().into_iter().collect(),
        );
        let path = host_module_source_path(&root, &module.specifier);
        let compiled = compile_host_module(&root, &path, &module)
            .expect("compile deterministic Host Module ESM shim");

        assert_eq!(
            compiled.data.descriptor.id,
            source_id(&root, &path).unwrap()
        );
        assert!(compiled.data.descriptor.imports.is_empty());
        assert_eq!(
            compiled
                .data
                .descriptor
                .exports
                .iter()
                .map(|export| export.export_name.as_str())
                .collect::<Vec<_>>(),
            ["add"]
        );
        assert!(
            !compiled.artifacts.is_empty(),
            "the synthetic Host Module must contain a verified OGMB Program artifact"
        );
    }

    #[test]
    fn static_host_module_wrapper_rejects_non_identifier_exports() {
        let root = fs::canonicalize(std::env::temp_dir()).expect("canonical temp directory");
        let module = HostModuleDefinition::host(
            "ogma:test-host-invalid",
            "1.0.0",
            HashSet::new().into_iter().collect(),
            ["not-valid".to_owned()].into_iter().collect(),
            HashSet::new().into_iter().collect(),
            HashSet::new().into_iter().collect(),
            HashSet::new().into_iter().collect(),
        );
        let path = host_module_source_path(&root, &module.specifier);
        let error = match compile_host_module(&root, &path, &module) {
            Ok(_) => {
                panic!("an export name that cannot be emitted as an ESM identifier is rejected")
            }
            Err(error) => error,
        };
        assert!(error.contains("cannot be represented"));
    }
}
