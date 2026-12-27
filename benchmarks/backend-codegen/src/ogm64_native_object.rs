//! Versioned, target-specific native object metadata for the isolated OGM-64 proof.
//!
//! This is build-time evidence only. It is deliberately not a production AOT
//! crate and does not change the interpreter-only dependency graph.

use anyhow::{Context as _, Result, bail, ensure};
use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// Stable identifier for the native object sidecar manifest.
pub const NATIVE_OBJECT_FORMAT: &str = "ogma.native-object";
/// Current sidecar manifest version.
pub const NATIVE_OBJECT_FORMAT_VERSION: &str = "1.0.0";
/// Canonical Core IR input contract used by this proof.
pub const CORE_IR_CONTRACT_VERSION: &str = "1.0.0";

/// Version of the production Ogma embedding ABI required by an artifact.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAbiVersion {
    /// ABI major version.
    pub major: u16,
    /// Minimum compatible ABI minor version.
    pub minimum_minor: u16,
    /// ABI patch version recorded by the build.
    pub patch: u16,
}

/// Object-file section metadata. No section data or process address is serialized.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SectionRecord {
    /// Object section name.
    pub name: String,
    /// Object-format section kind.
    pub kind: String,
    /// Section size in bytes.
    pub size_bytes: u64,
    /// Section alignment in bytes.
    pub alignment_bytes: u64,
}

/// Linker-visible symbol metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolRecord {
    /// Symbol name, when present in the object symbol table.
    pub name: String,
    /// Object symbol kind.
    pub kind: String,
    /// Object symbol scope as reported by the object format.
    pub scope: String,
    /// Whether the object format marks the symbol visible outside this object.
    pub global: bool,
    /// Whether the symbol is undefined in this object.
    pub undefined: bool,
}

/// A single object-file relocation record.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelocationRecord {
    /// Section containing the relocation.
    pub section: String,
    /// Relocation offset within that section.
    pub offset: u64,
    /// Object-format relocation kind.
    pub kind: String,
    /// Object-format relocation encoding.
    pub encoding: String,
    /// Relocation field width in bits.
    pub size_bits: u8,
    /// Referenced symbol, section, or absolute target.
    pub target: String,
    /// Explicit addend, if represented by the object format.
    pub addend: i64,
}

/// Inventory read from the native object itself.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectInventory {
    /// Object format, such as ELF, MachO, or Coff.
    pub object_format: String,
    /// Object architecture, as reported by the object parser.
    pub architecture: String,
    /// Whether the object uses a 64-bit target ABI.
    pub is_64_bit: bool,
    /// Whether the object uses little-endian byte order.
    pub little_endian: bool,
    /// All named sections and their metadata.
    pub sections: Vec<SectionRecord>,
    /// All named symbols and their metadata.
    pub symbols: Vec<SymbolRecord>,
    /// Relocations from every section.
    pub relocations: Vec<RelocationRecord>,
    /// Undefined external symbol names that must be provided by the host/link.
    pub required_symbols: Vec<String>,
}

/// Target platform metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRecord {
    /// Full target triple used for this code-generation run.
    pub triple: String,
    /// Object architecture.
    pub architecture: String,
    /// Object format.
    pub object_format: String,
    /// Target pointer width.
    pub pointer_width_bits: u8,
    /// Target endianness.
    pub endianness: String,
    /// CPU/feature selection used by the candidate backend.
    pub cpu_features: String,
    /// Whether this is only a host proof or an approved product support target.
    pub support_status: String,
}

/// Native entry-point ABI. Runtime object layout is intentionally absent.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EntryPointRecord {
    /// Canonical Core IR function identity.
    pub function_id: String,
    /// Exported native object symbol.
    pub symbol: String,
    /// Explicit calling convention.
    pub calling_convention: String,
    /// Canonical signature string understood by the Rust host probe.
    pub signature: String,
    /// Parameter value representations.
    pub parameters: Vec<String>,
    /// Return value representation.
    pub result: String,
}

/// Compiler/toolchain inputs needed to reproduce the object.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRecord {
    /// Exact source revision used for the proof.
    pub source_revision: String,
    /// Core IR contract version consumed by the native lowering.
    pub core_ir_contract: String,
    /// Native backend candidate name and pinned version.
    pub backend: String,
    /// Backend toolchain version, including LLVM when applicable.
    pub backend_toolchain: String,
    /// Rust toolchain used to build and link the host application.
    pub rustc_version: String,
    /// True only when a second emission with the same inputs was byte-identical.
    pub deterministic_reemission: bool,
    /// CRC32 of the independent second emission.
    pub second_emission_crc32: String,
}

/// Rust linker invocation and its output.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRecord {
    /// Link orchestration path used to invoke rustc and the target linker.
    pub driver: String,
    /// Cargo and rustc versions used by the link orchestration path.
    pub driver_version: String,
    /// Working directory from which the recorded command was executed.
    pub working_directory: String,
    /// Exact target-linker configuration, including relevant Cargo/Rust flags.
    pub target_linker_configuration: String,
    /// Version of the C compiler driver available to the Rust target linker.
    pub cc_toolchain_version: String,
    /// Version of the system linker installed in the proof environment.
    pub system_linker_version: String,
    /// Exact arguments passed to Cargo, including any absolute artifact paths.
    pub arguments: Vec<String>,
    /// Rust host executable filename.
    pub output_executable: String,
    /// Result reported by executing the linked host.
    pub execution_status: String,
}

/// Versioned sidecar manifest. It describes only a target-specific object file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeObjectManifest {
    /// Stable format identifier.
    pub format: String,
    /// Sidecar schema version.
    pub version: String,
    /// Candidate backend and its build toolchain.
    pub backend: String,
    /// Target metadata.
    pub target: TargetRecord,
    /// Required Runtime ABI compatibility.
    pub runtime_abi: RuntimeAbiVersion,
    /// Native entry-point contract.
    pub entry_point: EntryPointRecord,
    /// Target object file and its parsed inventory.
    pub object_file: ObjectFileRecord,
    /// Reproducible build inputs and measurements.
    pub build: BuildRecord,
    /// Link information is added after the Rust host has linked and executed.
    pub link: Option<LinkRecord>,
}

/// Object file contents and structural inventory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectFileRecord {
    /// Filename of the target object artifact.
    pub file_name: String,
    /// Exact object-file size.
    pub size_bytes: u64,
    /// CRC32 content fingerprint; this is not an authenticity signature.
    pub crc32: String,
    /// Sections, symbols, relocations and external symbol requirements.
    pub inventory: ObjectInventory,
}

fn expected_target_metadata(target_triple: &str) -> Result<(&'static str, &'static str, u8)> {
    let architecture = if target_triple.starts_with("x86_64-") {
        ("X86_64", 64)
    } else if target_triple.starts_with("aarch64-") {
        ("Aarch64", 64)
    } else if target_triple.starts_with("i686-") {
        ("I386", 32)
    } else {
        bail!("OGM-64 has no object metadata mapping for target triple {target_triple}");
    };
    let format = if target_triple.contains("linux") || target_triple.contains("freebsd") {
        "Elf"
    } else if target_triple.contains("windows") {
        "Coff"
    } else if target_triple.contains("apple") || target_triple.contains("darwin") {
        "MachO"
    } else {
        bail!("OGM-64 has no object format mapping for target triple {target_triple}");
    };
    Ok((architecture.0, format, architecture.1))
}

impl NativeObjectManifest {
    /// Creates a manifest from object bytes, not from compiler-side assumptions.
    #[allow(clippy::too_many_arguments)]
    pub fn from_object(
        backend: &str,
        backend_toolchain: &str,
        target_triple: &str,
        cpu_features: &str,
        runtime_abi: RuntimeAbiVersion,
        function_id: &str,
        symbol: &str,
        source_revision: &str,
        rustc_version: &str,
        deterministic_reemission: bool,
        second_emission_crc32: &str,
        file_name: &str,
        object_bytes: &[u8],
    ) -> Result<Self> {
        let inventory = inspect_object(object_bytes)?;
        let pointer_width_bits = if inventory.is_64_bit { 64 } else { 32 };
        let endianness = if inventory.little_endian {
            "little"
        } else {
            "big"
        };
        let target = TargetRecord {
            triple: target_triple.to_owned(),
            architecture: inventory.architecture.clone(),
            object_format: inventory.object_format.clone(),
            pointer_width_bits,
            endianness: endianness.to_owned(),
            cpu_features: cpu_features.to_owned(),
            support_status: "host-proof-only; not a production support declaration".to_owned(),
        };
        let entry_point = EntryPointRecord {
            function_id: function_id.to_owned(),
            symbol: symbol.to_owned(),
            calling_convention: "C".to_owned(),
            signature: "extern C fn(f64, f64) -> f64".to_owned(),
            parameters: vec!["f64".to_owned(), "f64".to_owned()],
            result: "f64".to_owned(),
        };
        let object_file = ObjectFileRecord {
            file_name: file_name.to_owned(),
            size_bytes: object_bytes.len() as u64,
            crc32: format!("{:08x}", crc32fast::hash(object_bytes)),
            inventory,
        };
        let manifest = Self {
            format: NATIVE_OBJECT_FORMAT.to_owned(),
            version: NATIVE_OBJECT_FORMAT_VERSION.to_owned(),
            backend: backend.to_owned(),
            target,
            runtime_abi,
            entry_point,
            object_file,
            build: BuildRecord {
                source_revision: source_revision.to_owned(),
                core_ir_contract: CORE_IR_CONTRACT_VERSION.to_owned(),
                backend: backend.to_owned(),
                backend_toolchain: backend_toolchain.to_owned(),
                rustc_version: rustc_version.to_owned(),
                deterministic_reemission,
                second_emission_crc32: second_emission_crc32.to_owned(),
            },
            link: None,
        };
        manifest.validate_header(target_triple, runtime_abi)?;
        Ok(manifest)
    }

    /// Validates compatibility and the full object inventory before linking/loading.
    pub fn validate(
        &self,
        object_bytes: &[u8],
        target_triple: &str,
        runtime_abi: RuntimeAbiVersion,
    ) -> Result<()> {
        self.validate_header(target_triple, runtime_abi)?;
        ensure!(
            self.object_file.size_bytes == object_bytes.len() as u64,
            "native object size mismatch: manifest={} actual={}",
            self.object_file.size_bytes,
            object_bytes.len()
        );
        let actual_crc32 = format!("{:08x}", crc32fast::hash(object_bytes));
        ensure!(
            self.object_file.crc32 == actual_crc32,
            "native object CRC32 mismatch: manifest={} actual={actual_crc32}",
            self.object_file.crc32
        );
        let actual_inventory = inspect_object(object_bytes)?;
        ensure!(
            self.object_file.inventory == actual_inventory,
            "native object structure differs from the manifest inventory"
        );
        let entry = actual_inventory
            .symbols
            .iter()
            .find(|symbol| symbol.name == self.entry_point.symbol)
            .context("manifest entry-point symbol is absent from the object")?;
        ensure!(
            !entry.undefined && entry.kind == "Text" && entry.global,
            "entry-point symbol {} is not an externally visible text definition",
            self.entry_point.symbol
        );
        ensure!(
            self.entry_point.calling_convention == "C"
                && self.entry_point.signature == "extern C fn(f64, f64) -> f64"
                && self.entry_point.parameters == ["f64", "f64"]
                && self.entry_point.result == "f64",
            "unsupported native entry-point calling convention or signature"
        );
        ensure!(
            self.build.deterministic_reemission,
            "native object was not byte-identical on a repeated emission"
        );
        ensure!(
            self.build.second_emission_crc32 == self.object_file.crc32,
            "second native emission fingerprint differs from the published object"
        );
        Ok(())
    }

    /// Validates version, target and runtime ABI independently of object bytes.
    pub fn validate_header(
        &self,
        target_triple: &str,
        runtime_abi: RuntimeAbiVersion,
    ) -> Result<()> {
        ensure!(
            self.format == NATIVE_OBJECT_FORMAT,
            "unsupported native artifact format: {}",
            self.format
        );
        ensure!(
            self.version == NATIVE_OBJECT_FORMAT_VERSION,
            "unsupported native artifact manifest version: {}",
            self.version
        );
        ensure!(
            self.target.triple == target_triple,
            "native object target mismatch: manifest={} host={target_triple}",
            self.target.triple
        );
        ensure!(
            self.runtime_abi.major == runtime_abi.major,
            "native object Runtime ABI major mismatch: required={} available={}",
            self.runtime_abi.major,
            runtime_abi.major
        );
        ensure!(
            self.runtime_abi.minimum_minor <= runtime_abi.minimum_minor,
            "native object requires Runtime ABI minor {}, available {}",
            self.runtime_abi.minimum_minor,
            runtime_abi.minimum_minor
        );
        let (expected_architecture, expected_format, expected_width) =
            expected_target_metadata(target_triple)?;
        ensure!(
            self.target.architecture == self.object_file.inventory.architecture
                && self.target.object_format == self.object_file.inventory.object_format,
            "target metadata does not match the object-file header"
        );
        ensure!(
            self.object_file.inventory.architecture == expected_architecture,
            "native object architecture {} does not match target triple {}",
            self.object_file.inventory.architecture,
            target_triple
        );
        ensure!(
            self.object_file.inventory.object_format == expected_format,
            "native object format {} does not match target triple {}",
            self.object_file.inventory.object_format,
            target_triple
        );
        ensure!(
            self.target.pointer_width_bits == expected_width
                && self.object_file.inventory.is_64_bit == (expected_width == 64),
            "target pointer width does not match the object-file header"
        );
        ensure!(
            self.object_file.inventory.little_endian,
            "OGM-64 currently supports only little-endian native targets"
        );
        let expected_endianness = if self.object_file.inventory.little_endian {
            "little"
        } else {
            "big"
        };
        ensure!(
            self.target.endianness == expected_endianness,
            "target endianness does not match the object-file header"
        );
        ensure!(
            self.backend == self.build.backend,
            "backend identity differs between artifact and build records"
        );
        ensure!(
            self.build.core_ir_contract == CORE_IR_CONTRACT_VERSION,
            "unsupported Core IR contract version: {}",
            self.build.core_ir_contract
        );
        Ok(())
    }

    /// Returns a stable JSON representation for the native manifest sidecar.
    pub fn to_pretty_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("serialize native object manifest")
    }
}

fn normalize_object_symbol_name(format: object::BinaryFormat, name: &str) -> String {
    if format == object::BinaryFormat::MachO {
        // Mach-O stores external C symbols with a leading underscore. The
        // artifact manifest stores the canonical ABI symbol without it.
        name.strip_prefix('_').unwrap_or(name).to_owned()
    } else {
        name.to_owned()
    }
}

/// Parses and inventories the target object file's sections, symbols and relocations.
pub fn inspect_object(bytes: &[u8]) -> Result<ObjectInventory> {
    let file = object::File::parse(bytes).context("parse target-native object file")?;
    ensure!(
        file.kind() == object::ObjectKind::Relocatable,
        "native artifact must be a relocatable object file, got {:?}",
        file.kind()
    );
    let mut sections = Vec::new();
    let mut relocations = Vec::new();

    for section in file.sections() {
        let name = section
            .name()
            .context("object section name is unreadable")?
            .to_owned();
        sections.push(SectionRecord {
            name: name.clone(),
            kind: format!("{:?}", section.kind()),
            size_bytes: section.size(),
            alignment_bytes: section.align(),
        });
        for (offset, relocation) in section.relocations() {
            let target = match relocation.target() {
                RelocationTarget::Symbol(index) => {
                    let symbol = file
                        .symbol_by_index(index)
                        .context("relocation references a missing object symbol")?;
                    let name = normalize_object_symbol_name(
                        file.format(),
                        symbol
                            .name()
                            .context("relocation symbol name is unreadable")?,
                    );
                    if !name.is_empty() {
                        format!("<symbol:{name}>")
                    } else {
                        // ELF commonly represents section-relative relocations
                        // with unnamed STT_SECTION symbols. They are local
                        // object structure, not unresolved host/runtime symbols.
                        match symbol.section() {
                            object::SymbolSection::Section(section_index) => {
                                let target_section = file.section_by_index(section_index).context(
                                    "unnamed relocation symbol references a missing section",
                                )?;
                                let section_name = target_section.name().context(
                                    "unnamed relocation target section name is unreadable",
                                )?;
                                format!("<section:{section_name}>")
                            }
                            object::SymbolSection::Undefined => {
                                bail!(
                                    "relocation references an unnamed undefined external symbol in section {name}"
                                )
                            }
                            section => format!("<anonymous-symbol:{index:?}:{section:?}>"),
                        }
                    }
                }
                RelocationTarget::Section(index) => {
                    let target_section = file
                        .section_by_index(index)
                        .context("relocation references a missing object section")?;
                    format!(
                        "<section:{}>",
                        target_section
                            .name()
                            .context("relocation target section name is unreadable")?
                    )
                }
                RelocationTarget::Absolute => "<absolute>".to_owned(),
                other => format!("{other:?}"),
            };
            relocations.push(RelocationRecord {
                section: name.clone(),
                offset,
                kind: format!("{:?}", relocation.kind()),
                encoding: format!("{:?}", relocation.encoding()),
                size_bits: relocation.size(),
                target,
                addend: relocation.addend(),
            });
        }
    }
    sections.sort_by(|left, right| left.name.cmp(&right.name));
    relocations.sort_by(|left, right| {
        (&left.section, left.offset, &left.kind, &left.target).cmp(&(
            &right.section,
            right.offset,
            &right.kind,
            &right.target,
        ))
    });

    let mut symbols = Vec::new();
    let mut required_symbols = BTreeSet::new();
    for symbol in file.symbols() {
        let name = normalize_object_symbol_name(
            file.format(),
            symbol.name().context("object symbol name is unreadable")?,
        );
        if name.is_empty() {
            continue;
        }
        let undefined = symbol.is_undefined();
        if undefined {
            required_symbols.insert(name.clone());
        }
        symbols.push(SymbolRecord {
            name,
            kind: format!("{:?}", symbol.kind()),
            scope: format!("{:?}", symbol.scope()),
            global: symbol.is_global(),
            undefined,
        });
    }
    symbols.sort_by(|left, right| {
        (
            &left.name,
            &left.undefined,
            &left.global,
            &left.kind,
            &left.scope,
        )
            .cmp(&(
                &right.name,
                &right.undefined,
                &right.global,
                &right.kind,
                &right.scope,
            ))
    });

    let architecture = file.architecture();
    // COFF does not carry the ELF-style class field. The object parser's
    // is_64 flag is therefore not authoritative for AMD64 COFF objects;
    // use the machine architecture encoded in the COFF header.
    let is_64_bit = match architecture {
        object::Architecture::X86_64 | object::Architecture::Aarch64 => true,
        object::Architecture::I386 => false,
        _ => file.is_64(),
    };

    Ok(ObjectInventory {
        object_format: format!("{:?}", file.format()),
        architecture: format!("{architecture:?}"),
        is_64_bit,
        little_endian: file.is_little_endian(),
        sections,
        symbols,
        relocations,
        required_symbols: required_symbols.into_iter().collect(),
    })
}

/// Returns unresolved object symbols that are not supplied by the target's
/// platform ABI/runtime contract.
///
/// MSVC-compatible COFF objects containing floating-point operations may
/// reference `_fltused`. The Microsoft CRT provides this marker and uses it
/// to pull in its floating-point support. Keep it visible in the manifest and
/// let the real Rust-host link prove that the CRT resolves it; no other
/// external symbol is implicitly accepted.
pub fn unsupported_required_symbols(
    target_triple: &str,
    required_symbols: &[String],
) -> Vec<String> {
    required_symbols
        .iter()
        .filter(|symbol| !(*symbol == "_fltused" && target_triple == "x86_64-pc-windows-msvc"))
        .cloned()
        .collect()
}

/// Removes Windows verbatim path prefixes before passing paths through Cargo/rustc.
///
/// Cargo accepts ordinary drive and UNC paths, while the extended `\\?\`
/// prefix can interact poorly with MSVC linker argument handling.
pub fn rustc_cargo_path(path: &Path, target_triple: &str) -> PathBuf {
    let path = path.to_string_lossy();
    if !target_triple.ends_with("-windows-msvc") {
        return PathBuf::from(path.as_ref());
    }

    if let Some(unc_path) = path.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc_path}"))
    } else if let Some(drive_path) = path.strip_prefix(r"\\?\") {
        PathBuf::from(drive_path)
    } else {
        PathBuf::from(path.as_ref())
    }
}

/// Formats an object path for `rustc -C link-arg` on the requested target.
///
/// MSVC accepts forward slashes in object paths. Use them in linker arguments
/// so the complete object path survives rustc's Windows linker argument handling.
pub fn rustc_link_arg_path(path: &Path, target_triple: &str) -> String {
    let normalized_path = rustc_cargo_path(path, target_triple);
    let path = normalized_path.to_string_lossy();
    if !target_triple.ends_with("-windows-msvc") {
        return path.into_owned();
    }

    // A leading //server/share can be parsed by link.exe as an option.
    // Keep UNC paths in native form while using forward slashes for drive paths.
    if path.starts_with(r"\\") || path.starts_with("//") {
        path.into_owned()
    } else {
        path.replace('\\', "/")
    }
}

/// Formats linker failures with the inputs needed to reproduce the failed invocation.
pub fn format_link_failure(
    backend: &str,
    target_triple: &str,
    object_crc32: &str,
    rustc_version: &str,
    command: &str,
    stdout: &str,
    stderr: &str,
) -> String {
    format!(
        "native object link failed\nbackend: {backend}\ntarget: {target_triple}\nobject CRC32: {object_crc32}\nrustc: {rustc_version}\ncommand: {command}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT_FIXTURE_ID: AtomicUsize = AtomicUsize::new(0);

    fn object_extension() -> &'static str {
        if cfg!(windows) { "obj" } else { "o" }
    }

    fn shared_library_extension() -> &'static str {
        if cfg!(windows) {
            "dll"
        } else if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        }
    }

    fn compile_c_object(
        source_path: &std::path::Path,
        object_path: &std::path::Path,
    ) -> std::process::Output {
        if cfg!(windows) {
            Command::new("clang-cl")
                .args(["/nologo", "/c"])
                .arg(source_path)
                .arg(format!("/Fo{}", object_path.display()))
                .output()
                .expect("clang-cl is required by the native object proof toolchain")
        } else {
            Command::new("cc")
                .args(["-c", "-fPIC"])
                .arg(source_path)
                .arg("-o")
                .arg(object_path)
                .output()
                .expect("C compiler is required by the native object proof toolchain")
        }
    }

    fn compile_c_shared_library(
        source_path: &std::path::Path,
        library_path: &std::path::Path,
    ) -> std::process::Output {
        if cfg!(windows) {
            Command::new("clang-cl")
                .args(["/nologo", "/LD"])
                .arg(source_path)
                .arg("/link")
                .arg(format!("/OUT:{}", library_path.display()))
                .output()
                .expect("clang-cl and the MSVC linker are required by the native object proof toolchain")
        } else if cfg!(target_os = "macos") {
            Command::new("cc")
                .args(["-dynamiclib", "-fPIC"])
                .arg(source_path)
                .arg("-o")
                .arg(library_path)
                .output()
                .expect("Apple Clang is required by the native object proof toolchain")
        } else {
            Command::new("cc")
                .args(["-shared", "-fPIC"])
                .arg(source_path)
                .arg("-o")
                .arg(library_path)
                .output()
                .expect("C compiler and system linker are required by the native object proof toolchain")
        }
    }

    fn link_object_requiring_resolved_symbols(
        object_path: &std::path::Path,
        library_path: &std::path::Path,
    ) -> std::process::Output {
        if cfg!(windows) {
            Command::new("link.exe")
                .args(["/DLL", "/NOENTRY"])
                .arg(object_path)
                .arg(format!("/OUT:{}", library_path.display()))
                .output()
                .expect("MSVC linker is required by the native object proof toolchain")
        } else if cfg!(target_os = "macos") {
            Command::new("cc")
                .args(["-dynamiclib", "-Wl,-undefined,error"])
                .arg(object_path)
                .arg("-o")
                .arg(library_path)
                .output()
                .expect("Apple linker is required by the native object proof toolchain")
        } else {
            Command::new("cc")
                .args(["-shared", "-Wl,--no-undefined"])
                .arg(object_path)
                .arg("-o")
                .arg(library_path)
                .output()
                .expect("system linker is required by the native object proof toolchain")
        }
    }

    fn compile_manifest_test_object() -> Vec<u8> {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let stem = format!("ogm64-manifest-{}-{id}", std::process::id());
        let directory = std::env::temp_dir();
        let source_path = directory.join(format!("{stem}.c"));
        let object_path = directory.join(format!("{stem}.{}", object_extension()));
        std::fs::write(
            &source_path,
            "static double ogma_test_local(double left, double right) { return left + right; }\ndouble ogma_test_entry(double left, double right) { return ogma_test_local(left, right); }\n",
        )
        .unwrap();

        let output = compile_c_object(&source_path, &object_path);
        assert!(
            output.status.success(),
            "manifest fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(&object_path).unwrap();
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(object_path);
        bytes
    }

    fn compile_manifest_test_shared_library() -> Vec<u8> {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let stem = format!("ogm64-manifest-shared-{}-{id}", std::process::id());
        let directory = std::env::temp_dir();
        let source_path = directory.join(format!("{stem}.c"));
        let library_path = directory.join(format!("{stem}.{}", shared_library_extension()));
        std::fs::write(
            &source_path,
            "double ogma_shared_entry(double left, double right) { return left + right; }\n",
        )
        .unwrap();

        let output = compile_c_shared_library(&source_path, &library_path);
        assert!(
            output.status.success(),
            "shared-library fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(&library_path).unwrap();
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(library_path);
        bytes
    }

    fn manifest_for_test_object(bytes: &[u8]) -> (NativeObjectManifest, String) {
        let target = target_lexicon::HOST.to_string();
        let crc32 = format!("{:08x}", crc32fast::hash(bytes));
        let manifest = NativeObjectManifest::from_object(
            "cranelift",
            "test object toolchain",
            &target,
            "test-only host feature selection",
            runtime_abi(),
            "fn0",
            "ogma_test_entry",
            "test-revision",
            "rustc test",
            true,
            &crc32,
            &format!("ogma-test.{}", object_extension()),
            bytes,
        )
        .unwrap();
        (manifest, target)
    }

    fn runtime_abi() -> RuntimeAbiVersion {
        RuntimeAbiVersion {
            major: 1,
            minimum_minor: 0,
            patch: 0,
        }
    }

    fn minimal_manifest() -> NativeObjectManifest {
        NativeObjectManifest {
            format: NATIVE_OBJECT_FORMAT.to_owned(),
            version: NATIVE_OBJECT_FORMAT_VERSION.to_owned(),
            backend: "cranelift".to_owned(),
            target: TargetRecord {
                triple: "x86_64-unknown-linux-gnu".to_owned(),
                architecture: "X86_64".to_owned(),
                object_format: "Elf".to_owned(),
                pointer_width_bits: 64,
                endianness: "little".to_owned(),
                cpu_features: "host".to_owned(),
                support_status: "host-proof-only".to_owned(),
            },
            runtime_abi: runtime_abi(),
            entry_point: EntryPointRecord {
                function_id: "fn0".to_owned(),
                symbol: "ogma_test".to_owned(),
                calling_convention: "C".to_owned(),
                signature: "extern C fn(f64, f64) -> f64".to_owned(),
                parameters: vec!["f64".to_owned(), "f64".to_owned()],
                result: "f64".to_owned(),
            },
            object_file: ObjectFileRecord {
                file_name: "test.o".to_owned(),
                size_bytes: 0,
                crc32: "00000000".to_owned(),
                inventory: ObjectInventory {
                    object_format: "Elf".to_owned(),
                    architecture: "X86_64".to_owned(),
                    is_64_bit: true,
                    little_endian: true,
                    sections: Vec::new(),
                    symbols: Vec::new(),
                    relocations: Vec::new(),
                    required_symbols: Vec::new(),
                },
            },
            build: BuildRecord {
                source_revision: "test".to_owned(),
                core_ir_contract: CORE_IR_CONTRACT_VERSION.to_owned(),
                backend: "cranelift".to_owned(),
                backend_toolchain: "0.137.2".to_owned(),
                rustc_version: "rustc test".to_owned(),
                deterministic_reemission: true,
                second_emission_crc32: "00000000".to_owned(),
            },
            link: None,
        }
    }

    #[test]
    fn macho_external_c_symbols_are_normalized_but_elf_and_coff_names_are_preserved() {
        assert_eq!(
            normalize_object_symbol_name(object::BinaryFormat::MachO, "_ogma_entry"),
            "ogma_entry"
        );
        assert_eq!(
            normalize_object_symbol_name(object::BinaryFormat::Elf, "_ogma_entry"),
            "_ogma_entry"
        );
        assert_eq!(
            normalize_object_symbol_name(object::BinaryFormat::Coff, "_ogma_entry"),
            "_ogma_entry"
        );
    }

    #[test]
    fn manifest_header_rejects_runtime_abi_mismatch_before_linking() {
        let manifest = minimal_manifest();
        let mut incompatible = runtime_abi();
        incompatible.major = 2;
        let error = manifest
            .validate_header("x86_64-unknown-linux-gnu", incompatible)
            .expect_err("incompatible ABI must fail closed");
        assert!(error.to_string().contains("Runtime ABI major mismatch"));
    }

    #[test]
    fn manifest_header_rejects_target_mismatch_before_linking() {
        let manifest = minimal_manifest();
        let error = manifest
            .validate_header("aarch64-unknown-linux-gnu", runtime_abi())
            .expect_err("target mismatch must fail closed");
        assert!(error.to_string().contains("target mismatch"));
    }

    #[test]
    fn manifest_rejects_unknown_serialized_fields() {
        let mut value = serde_json::to_value(minimal_manifest()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("rust_pointer".to_owned(), json!("0xdeadbeef"));
        assert!(serde_json::from_value::<NativeObjectManifest>(value).is_err());
    }

    #[test]
    fn portable_bytecode_is_not_accepted_as_native_object() {
        let error = inspect_object(b"OGMB\x01\x00\x00\x00not-an-object")
            .expect_err("portable bytecode must not parse as a native object");
        assert!(error.to_string().contains("parse target-native object"));
    }

    #[test]
    fn msvc_cargo_path_strips_drive_verbatim_prefix() {
        let path = Path::new(r"\\?\D:\ogm64-proof\cranelift\ogma-native.obj");
        assert_eq!(
            rustc_cargo_path(path, "x86_64-pc-windows-msvc"),
            PathBuf::from(r"D:\ogm64-proof\cranelift\ogma-native.obj")
        );
    }

    #[test]
    fn msvc_cargo_path_converts_verbatim_unc_prefix() {
        let path = Path::new(r"\\?\UNC\build-host\ogma\ogma-native.obj");
        assert_eq!(
            rustc_cargo_path(path, "x86_64-pc-windows-msvc"),
            PathBuf::from(r"\\build-host\ogma\ogma-native.obj")
        );
    }

    #[test]
    fn msvc_link_argument_normalizes_windows_object_paths() {
        let path = Path::new(r"D:\ogm64-proof\cranelift\ogma-native.obj");
        assert_eq!(
            rustc_link_arg_path(path, "x86_64-pc-windows-msvc"),
            "D:/ogm64-proof/cranelift/ogma-native.obj"
        );
    }

    #[test]
    fn msvc_link_argument_preserves_unc_paths() {
        let path = Path::new(r"\\build-host\ogma\cranelift\ogma-native.obj");
        assert_eq!(
            rustc_link_arg_path(path, "x86_64-pc-windows-msvc"),
            r"\\build-host\ogma\cranelift\ogma-native.obj"
        );

        let verbatim = Path::new(r"\\?\UNC\build-host\ogma\cranelift\ogma-native.obj");
        assert_eq!(
            rustc_link_arg_path(verbatim, "x86_64-pc-windows-msvc"),
            r"\\build-host\ogma\cranelift\ogma-native.obj"
        );
    }

    #[test]
    fn non_msvc_link_argument_preserves_native_object_paths() {
        let path = Path::new("/tmp/ogm64-proof/cranelift/ogma-native.o");
        assert_eq!(
            rustc_link_arg_path(path, "x86_64-unknown-linux-gnu"),
            "/tmp/ogm64-proof/cranelift/ogma-native.o"
        );
    }

    #[test]
    fn linker_failure_diagnostics_retain_reproducible_inputs() {
        let diagnostic = format_link_failure(
            "cranelift",
            "x86_64-unknown-linux-gnu",
            "12ab34cd",
            "rustc 1.100.0",
            "rustc host.rs -C link-arg=module.o -o host",
            "",
            "undefined reference to missing_runtime_symbol",
        );
        assert!(diagnostic.contains("target: x86_64-unknown-linux-gnu"));
        assert!(diagnostic.contains("object CRC32: 12ab34cd"));
        assert!(diagnostic.contains("missing_runtime_symbol"));
        assert!(diagnostic.contains("rustc host.rs -C link-arg=module.o -o host"));
    }

    #[test]
    fn linker_rejects_object_with_unresolved_runtime_symbol() {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let stem = format!("ogm64-unresolved-link-{}-{id}", std::process::id());
        let directory = std::env::temp_dir();
        let source_path = directory.join(format!("{stem}.c"));
        let object_path = directory.join(format!("{stem}.{}", object_extension()));
        let library_path = directory.join(format!("{stem}.{}", shared_library_extension()));
        let source = concat!(
            "extern double ogma_missing_runtime_symbol(double);\n",
            "double ogma_unresolved_entry(double value) { ",
            "return ogma_missing_runtime_symbol(value); }\n",
        );
        std::fs::write(&source_path, source).unwrap();

        let compile = compile_c_object(&source_path, &object_path);
        assert!(
            compile.status.success(),
            "unresolved-symbol fixture compilation failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );

        let link_command = if cfg!(windows) {
            format!(
                "link.exe /DLL /NOENTRY {} /OUT:{}",
                object_path.display(),
                library_path.display()
            )
        } else if cfg!(target_os = "macos") {
            format!(
                "cc -dynamiclib -Wl,-undefined,error {} -o {}",
                object_path.display(),
                library_path.display()
            )
        } else {
            format!(
                "cc -shared -Wl,--no-undefined {} -o {}",
                object_path.display(),
                library_path.display()
            )
        };
        let link = link_object_requiring_resolved_symbols(&object_path, &library_path);
        assert!(
            !link.status.success(),
            "linker unexpectedly accepted an unresolved Runtime symbol"
        );

        let object = std::fs::read(&object_path).unwrap();
        let rustc = Command::new("rustc")
            .arg("--version")
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_else(|_| "rustc version unavailable".to_owned());
        let diagnostic = format_link_failure(
            "cranelift",
            &target_lexicon::HOST.to_string(),
            &format!("{:08x}", crc32fast::hash(&object)),
            &rustc,
            &link_command,
            &String::from_utf8_lossy(&link.stdout),
            &String::from_utf8_lossy(&link.stderr),
        );
        assert!(diagnostic.contains("target:"));
        assert!(diagnostic.contains("object CRC32:"));
        assert!(diagnostic.contains("ogma_missing_runtime_symbol"));
        assert!(diagnostic.contains(&link_command));

        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(object_path);
        let _ = std::fs::remove_file(library_path);
    }

    #[test]
    fn object_inventory_records_real_external_symbol_relocations() {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let stem = format!("ogm64-relocation-{}-{id}", std::process::id());
        let directory = std::env::temp_dir();
        let source_path = directory.join(format!("{stem}.c"));
        let object_path = directory.join(format!("{stem}.{}", object_extension()));
        std::fs::write(
            &source_path,
            "extern double ogm64_external(double);\ndouble ogm64_relocation_fixture(double value) { return ogm64_external(value); }\n",
        )
        .unwrap();

        let output = compile_c_object(&source_path, &object_path);
        assert!(
            output.status.success(),
            "C relocation fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let bytes = std::fs::read(&object_path).unwrap();
        let inventory = inspect_object(&bytes).unwrap();
        assert!(
            !inventory.relocations.is_empty(),
            "real compiler-generated object should contain at least one relocation"
        );
        assert!(
            inventory
                .required_symbols
                .iter()
                .any(|symbol| symbol == "ogm64_external"),
            "external relocation target was not recorded: {:?}",
            inventory.required_symbols
        );
        assert!(
            inventory
                .relocations
                .iter()
                .any(|relocation| relocation.target == "<symbol:ogm64_external>"),
            "relocation target kind and symbol name were not retained: {:?}",
            inventory.relocations
        );
        let entry = inventory
            .symbols
            .iter()
            .find(|symbol| symbol.name == "ogm64_relocation_fixture")
            .expect("C object entry point must be inventoried");
        assert_eq!(entry.kind, "Text");
        assert!(
            entry.global,
            "compiler emitted a non-global test entry point"
        );

        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(object_path);
    }

    #[test]
    fn host_target_mapping_is_explicit_and_rejects_unknown_targets() {
        assert_eq!(
            expected_target_metadata("x86_64-unknown-linux-gnu").unwrap(),
            ("X86_64", "Elf", 64)
        );
        assert_eq!(
            expected_target_metadata("x86_64-pc-windows-msvc").unwrap(),
            ("X86_64", "Coff", 64)
        );
        assert_eq!(
            expected_target_metadata("x86_64-apple-darwin").unwrap(),
            ("X86_64", "MachO", 64)
        );
        assert_eq!(
            expected_target_metadata("aarch64-unknown-linux-gnu").unwrap(),
            ("Aarch64", "Elf", 64)
        );
        assert!(expected_target_metadata("wasm32-unknown-unknown").is_err());
    }

    #[test]
    fn runtime_abi_minor_is_forward_checked() {
        let mut manifest = minimal_manifest();
        manifest.runtime_abi.minimum_minor = 1;
        let error = manifest
            .validate_header("x86_64-unknown-linux-gnu", runtime_abi())
            .expect_err("newer minimum ABI minor must fail closed");
        assert!(error.to_string().contains("ABI minor"));
    }
    #[test]
    fn emitted_manifest_round_trips_and_validates_the_object_before_linking() {
        let bytes = compile_manifest_test_object();
        let (manifest, target) = manifest_for_test_object(&bytes);
        let serialized = manifest.to_pretty_json().unwrap();
        let parsed: NativeObjectManifest = serde_json::from_str(&serialized).unwrap();

        parsed.validate(&bytes, &target, runtime_abi()).unwrap();
        assert_eq!(parsed.object_file.size_bytes, bytes.len() as u64);
        assert_eq!(
            parsed.object_file.crc32,
            format!("{:08x}", crc32fast::hash(&bytes))
        );
    }

    #[test]
    fn manifest_rejects_object_size_fingerprint_and_inventory_changes() {
        let bytes = compile_manifest_test_object();
        let (manifest, target) = manifest_for_test_object(&bytes);

        let mut wrong_size = manifest.clone();
        wrong_size.object_file.size_bytes += 1;
        assert!(
            wrong_size
                .validate(&bytes, &target, runtime_abi())
                .unwrap_err()
                .to_string()
                .contains("size mismatch")
        );

        let mut wrong_inventory = manifest.clone();
        wrong_inventory.object_file.inventory.sections.clear();
        assert!(
            wrong_inventory
                .validate(&bytes, &target, runtime_abi())
                .unwrap_err()
                .to_string()
                .contains("structure differs")
        );

        let mut changed_bytes = bytes.clone();
        changed_bytes[0] ^= 0xff;
        assert!(
            manifest
                .validate(&changed_bytes, &target, runtime_abi())
                .unwrap_err()
                .to_string()
                .contains("CRC32 mismatch")
        );
    }

    #[test]
    fn manifest_rejects_non_global_entry_points_and_unsupported_abis() {
        let bytes = compile_manifest_test_object();
        let (manifest, target) = manifest_for_test_object(&bytes);
        let inventory = inspect_object(&bytes).unwrap();
        assert!(
            inventory.symbols.iter().any(|symbol| {
                symbol.name == "ogma_test_local"
                    && !symbol.undefined
                    && symbol.kind == "Text"
                    && !symbol.global
            }),
            "manifest test fixture must contain a non-global text definition"
        );

        let mut local_entry = manifest.clone();
        local_entry.entry_point.symbol = "ogma_test_local".to_owned();
        let error = local_entry
            .validate(&bytes, &target, runtime_abi())
            .expect_err("local text symbol must not be accepted as an exported entry");
        assert!(
            error
                .to_string()
                .contains("not an externally visible text definition")
        );

        let mut wrong_abi = manifest;
        wrong_abi.entry_point.calling_convention = "Rust".to_owned();
        let error = wrong_abi
            .validate(&bytes, &target, runtime_abi())
            .expect_err("unsupported entry ABI must fail before linking");
        assert!(
            error
                .to_string()
                .contains("calling convention or signature")
        );
    }

    #[test]
    fn required_symbols_allow_only_the_msvc_floating_point_marker() {
        let fltused = vec!["_fltused".to_owned()];
        assert!(unsupported_required_symbols("x86_64-pc-windows-msvc", &fltused).is_empty());

        let windows_unknown = vec!["_fltused".to_owned(), "ogma_missing_host_api".to_owned()];
        assert_eq!(
            unsupported_required_symbols("x86_64-pc-windows-msvc", &windows_unknown),
            vec!["ogma_missing_host_api".to_owned()]
        );

        assert_eq!(
            unsupported_required_symbols("x86_64-unknown-linux-gnu", &fltused),
            vec!["_fltused".to_owned()]
        );
        assert_eq!(
            unsupported_required_symbols("x86_64-apple-darwin", &fltused),
            vec!["_fltused".to_owned()]
        );
        assert_eq!(
            unsupported_required_symbols(
                "x86_64-pc-windows-msvc",
                &["ogma_runtime_dispatch".to_owned()]
            ),
            vec!["ogma_runtime_dispatch".to_owned()]
        );
    }

    #[test]
    fn shared_libraries_are_not_accepted_as_relocatable_native_objects() {
        let bytes = compile_manifest_test_shared_library();
        let error = inspect_object(&bytes)
            .expect_err("a shared library must not satisfy the relocatable object contract");
        assert!(
            error
                .to_string()
                .contains("must be a relocatable object file")
        );
    }
}
