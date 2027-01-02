//! OGM-69 native debug metadata and artifact provenance.
//!
//! This module is compiled only into the isolated backend-codegen evidence crate.
//! It does not add either native backend to the production dependency graph.

use anyhow::{Context as _, Result, bail, ensure};
use gimli::{
    DW_LANG_lo_user, Encoding, LineEncoding, LittleEndian, constants,
    write::{
        Address, AttributeValue, DwarfUnit, EndianVec, FileId, LineProgram, LineString,
        RelocateWriter, Relocation as DwarfRelocation, RelocationTarget as DwarfRelocationTarget,
        Sections,
    },
};
use object::write::{
    Object, Relocation, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind, Symbol,
    SymbolFlags, SymbolKind, SymbolScope, SymbolSection,
};
use ogma_core_ir::{
    FunctionDocument, Source, SourceFile, SourceFrame, SourceLanguage, SourcePosition,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
    sync::{Arc, Mutex},
};

use super::{BindingKind, NativeCodeRange, NativeFunction};

pub const NATIVE_DEBUG_FORMAT: &str = "ogma.native-debug";
pub const NATIVE_DEBUG_VERSION: &str = "1.1.0";
pub const OGMA_DWARF_LANGUAGE: u32 = 0x8000;
const LLVM_DWARF_C89_LANGUAGE: u16 = 0x0001;
pub const HYBRID_NATIVE_RELEASE_PROFILE_ID: &str = "hybrid-native-release";

/// Validate the configured hybrid-native Release policy before producing
/// post-mortem artifacts. This keeps the proof tied to the repository profile
/// instead of silently exercising an unrelated ad-hoc strip configuration.
pub fn validate_hybrid_native_release_profile(repository_root: &Path) -> Result<JsonValue> {
    let path = repository_root.join("contracts/runtime-profiles/v1/profiles.json");
    let contents = fs::read(&path)
        .with_context(|| format!("read runtime profile contract {}", path.display()))?;
    let profile_set: JsonValue =
        serde_json::from_slice(&contents).context("parse runtime profile contract")?;
    validate_hybrid_native_release_profile_document(&profile_set)
}

fn validate_hybrid_native_release_profile_document(profile_set: &JsonValue) -> Result<JsonValue> {
    let profiles = profile_set
        .get("profiles")
        .and_then(JsonValue::as_array)
        .context("runtime profile contract has no profiles array")?;
    let profile = profiles
        .iter()
        .find(|profile| {
            profile.get("id").and_then(JsonValue::as_str) == Some(HYBRID_NATIVE_RELEASE_PROFILE_ID)
        })
        .context("runtime profile contract is missing hybrid-native-release")?;

    ensure!(
        profile.get("buildMode").and_then(JsonValue::as_str) == Some("release"),
        "hybrid-native-release must use release build mode"
    );
    ensure!(
        profile.get("executionBackend").and_then(JsonValue::as_str) == Some("hybrid-native"),
        "hybrid-native-release must select the hybrid-native execution backend"
    );

    let tooling = profile
        .get("tooling")
        .context("hybrid-native-release has no tooling policy")?;
    for key in [
        "debuggerApi",
        "interpreterHooks",
        "dapTransport",
        "inspector",
        "inspectorUi",
        "repl",
        "profilerHooks",
        "hotReload",
    ] {
        ensure!(
            tooling.get(key).and_then(JsonValue::as_bool) == Some(false),
            "hybrid-native-release must disable interactive tooling {key}"
        );
    }

    let metadata = profile
        .get("metadata")
        .context("hybrid-native-release has no metadata policy")?;
    for (key, expected) in [
        ("sourceDebugMetadata", "stripped"),
        ("sourceMaps", "external"),
        ("debugSymbols", "external"),
        ("crashArtifacts", "external"),
    ] {
        ensure!(
            metadata.get(key).and_then(JsonValue::as_str) == Some(expected),
            "hybrid-native-release metadata policy {key} must be {expected}"
        );
    }

    let rust_build = profile
        .get("rustBuild")
        .context("hybrid-native-release has no Rust build policy")?;
    ensure!(
        rust_build.get("debug").and_then(JsonValue::as_bool) == Some(true)
            && rust_build.get("strip").and_then(JsonValue::as_str) == Some("debuginfo"),
        "hybrid-native-release must retain Rust symbols while extracting external debug information"
    );

    let aot_build = profile
        .get("aotBuild")
        .context("hybrid-native-release has no AOT build policy")?;
    ensure!(
        aot_build.get("enabled").and_then(JsonValue::as_bool) == Some(true)
            && aot_build.get("optimization").and_then(JsonValue::as_str) == Some("aggressive")
            && aot_build.get("debugInfo").and_then(JsonValue::as_str) == Some("full")
            && aot_build.get("symbols").and_then(JsonValue::as_str) == Some("external"),
        "hybrid-native-release must emit full debug information and external AOT symbols"
    );

    let excluded = profile
        .get("excludeComponents")
        .and_then(JsonValue::as_array)
        .context("hybrid-native-release has no excluded component list")?;
    for component in [
        "debugger-api",
        "interpreter-debug-hooks",
        "dap-transport",
        "runtime-inspector",
        "inspector-ui",
        "repl",
        "profiler-hooks",
        "hot-reload",
    ] {
        ensure!(
            excluded.iter().any(|item| item.as_str() == Some(component)),
            "hybrid-native-release must exclude interactive component {component}"
        );
    }

    let feature_flags = profile
        .get("featureFlags")
        .and_then(JsonValue::as_array)
        .context("hybrid-native-release has no feature flag list")?;
    for flag in [
        "debug.api",
        "debug.interpreter-hooks",
        "tools.dap-transport",
    ] {
        ensure!(
            !feature_flags.iter().any(|item| item.as_str() == Some(flag)),
            "hybrid-native-release must not enable interactive feature {flag}"
        );
    }

    Ok(json!({
        "id": HYBRID_NATIVE_RELEASE_PROFILE_ID,
        "build_mode": "release",
        "execution_backend": "hybrid-native",
        "interactive_debugger": false,
        "dap_transport": false,
        "inspector": false,
        "source_debug_metadata": "stripped",
        "source_maps": "external",
        "debug_symbols": "external",
        "crash_artifacts": "external",
        "rust_strip_policy": "debuginfo",
        "aot_debug_info": "full",
        "aot_symbols": "external",
        "policy_verified": true
    }))
}

fn normalize_llvm_source_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut relative_path = normalized.as_str();
    while let Some(remainder) = relative_path.strip_prefix("./") {
        relative_path = remainder;
    }
    relative_path.to_owned()
}

fn llvm_source_file_parts(path: &str) -> Result<(String, String)> {
    let filename = normalize_llvm_source_path(path);
    ensure!(!filename.is_empty(), "LLVM source path is empty");
    // LLVM derives DW_AT_comp_dir from DIFile.directory and also copies that
    // directory into the line-table directory table. Keep it empty and store
    // the repository-relative path in the file name so the two are not joined
    // twice by addr2line.
    Ok((String::new(), filename))
}

type SourceFileContents<'a> = HashMap<String, (&'a SourceFile, String)>;
type SourceLocation<'a> = (
    &'a str,
    SourcePosition,
    SourcePosition,
    Option<&'a str>,
    &'a [String],
    &'a [SourceFrame],
);

/// One source file whose exact bytes were used to create debug metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DebugSourceFile {
    pub id: String,
    pub path: String,
    pub language: String,
    pub sha256: String,
}

/// A native artifact bound to its exact bytes and target.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DebugArtifact {
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub sections: Vec<String>,
}

/// Backend capabilities are explicit; unsupported entries are not inferred from
/// the presence of a debug section.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DebugCapabilities {
    pub line_tables: bool,
    pub function_symbols: bool,
    pub lexical_scopes: bool,
    pub parameter_locations: bool,
    pub local_variable_locations: bool,
    pub inline_frames: bool,
    pub tail_call_frames: bool,
    pub unwind_and_exception_metadata: bool,
    pub separate_postmortem_symbols: bool,
}

/// Source mapping retained alongside the native artifacts.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DebugSourceRange {
    /// Function-relative code offset when the backend exposes it before final linking.
    /// LLVM leaves these unresolved here; its relocated DWARF line table is authoritative.
    pub start: Option<u32>,
    pub end: Option<u32>,
    pub source_id: String,
    pub file_id: String,
    pub path: String,
    pub line: u32,
    pub column_utf16: u32,
    pub dwarf_column: u64,
    pub end_line: u32,
    pub end_column_utf16: u32,
    pub end_column_dwarf: u64,
    pub scope: Option<String>,
    pub bindings: Vec<String>,
    pub inline_chain: Vec<SourceFrame>,
}

/// Compiler-generated range with an explicit reason and no fabricated user span.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DebugGeneratedRange {
    /// Function-relative code offset when exposed by the backend.
    pub start: Option<u32>,
    pub end: Option<u32>,
    pub source_id: String,
    pub reason: String,
    pub scope: Option<String>,
    pub bindings: Vec<String>,
    pub inline_chain: Vec<SourceFrame>,
}

/// Versioned debug-artifact manifest. It binds symbols and source spans to the
/// exact code bytes, source bytes, target and compiler revision.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct NativeDebugManifest {
    pub format: String,
    pub version: String,
    pub backend: String,
    pub target_triple: String,
    pub source_revision: String,
    pub compiler: String,
    pub core_ir_contract: String,
    pub native_abi: NativeAbiVersion,
    pub optimization_profile: String,
    pub release_profile: String,
    pub dwarf_version: u16,
    pub dwarf_language: String,
    pub function_id: String,
    pub function_name: String,
    pub linkage_name: String,
    pub code: DebugArtifact,
    pub debug: DebugArtifact,
    pub linked_executable: DebugArtifact,
    pub postmortem_symbols: DebugArtifact,
    pub source_files: Vec<DebugSourceFile>,
    pub source_ranges: Vec<DebugSourceRange>,
    pub generated_ranges: Vec<DebugGeneratedRange>,
    pub capabilities: DebugCapabilities,
}

/// Native ABI identity embedded in the debug manifest.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativeAbiVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl NativeDebugManifest {
    pub fn validate(
        &self,
        code_path: &Path,
        debug_path: &Path,
        executable_path: &Path,
        symbols_path: &Path,
    ) -> Result<()> {
        ensure!(
            self.format == NATIVE_DEBUG_FORMAT,
            "unsupported native debug manifest format"
        );
        ensure!(
            self.version == NATIVE_DEBUG_VERSION,
            "unsupported native debug manifest version"
        );
        ensure!(
            !self.source_revision.is_empty(),
            "native debug manifest has no source revision"
        );
        ensure!(
            !self.compiler.is_empty(),
            "native debug manifest has no compiler identity"
        );
        ensure!(
            self.core_ir_contract == "ogma.core-ir/1.0.0",
            "unsupported Core IR contract in debug manifest"
        );
        ensure!(
            !self.optimization_profile.is_empty(),
            "native debug manifest has no optimization profile"
        );
        ensure!(
            self.release_profile == HYBRID_NATIVE_RELEASE_PROFILE_ID,
            "native debug manifest is not bound to the verified hybrid-native Release profile"
        );
        ensure!(
            self.target_triple == "x86_64-unknown-linux-gnu",
            "OGM-69 proof target mismatch"
        );
        validate_artifact(&self.code, code_path)?;
        validate_artifact(&self.debug, debug_path)?;
        validate_artifact(&self.linked_executable, executable_path)?;
        validate_artifact(&self.postmortem_symbols, symbols_path)?;
        ensure!(
            self.capabilities.line_tables,
            "native debug manifest claims no line tables"
        );
        ensure!(
            self.capabilities.function_symbols,
            "native debug manifest claims no function symbols"
        );
        ensure!(
            self.capabilities.separate_postmortem_symbols,
            "post-mortem symbols are not preserved separately"
        );
        ensure!(
            !self.source_files.is_empty(),
            "native debug manifest has no source files"
        );
        ensure!(
            !self.source_ranges.is_empty(),
            "native debug manifest has no source ranges"
        );
        for range in &self.source_ranges {
            match (range.start, range.end) {
                (Some(start), Some(end)) => {
                    ensure!(start < end, "invalid native debug source range")
                }
                (None, None) => {}
                _ => bail!("native debug source range has only one code offset"),
            }
            ensure!(range.line > 0, "native debug source line is not one-based");
            ensure!(
                self.source_files
                    .iter()
                    .any(|file| file.id == range.file_id && file.path == range.path),
                "native debug range refers to an unknown source file"
            );
            for frame in &range.inline_chain {
                ensure!(
                    self.source_files.iter().any(|file| file.id == frame.file),
                    "native debug inline frame references an unknown source file"
                );
            }
        }
        for range in &self.generated_ranges {
            match (range.start, range.end) {
                (Some(start), Some(end)) => {
                    ensure!(start < end, "invalid generated native code range")
                }
                (None, None) => {}
                _ => bail!("generated native code range has only one code offset"),
            }
            ensure!(
                !range.reason.trim().is_empty(),
                "generated native code range has no reason"
            );
            for frame in &range.inline_chain {
                ensure!(
                    self.source_files.iter().any(|file| file.id == frame.file),
                    "generated range inline frame references an unknown source file"
                );
            }
        }
        Ok(())
    }
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn artifact(path: &Path) -> Result<DebugArtifact> {
    use object::{Object as _, ObjectSection as _};

    let bytes =
        fs::read(path).with_context(|| format!("read native debug artifact {}", path.display()))?;
    let parsed = object::File::parse(bytes.as_slice())
        .with_context(|| format!("parse native artifact {}", path.display()))?;
    let mut sections = parsed
        .sections()
        .map(|section| section.name().map(str::to_owned))
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("read native artifact sections {}", path.display()))?;
    sections.sort();
    sections.dedup();
    Ok(DebugArtifact {
        file: path
            .file_name()
            .context("artifact path has no filename")?
            .to_string_lossy()
            .into_owned(),
        size: bytes.len() as u64,
        sha256: sha256(&bytes),
        sections,
    })
}

/// Read one bounded ULEB128 value from a DWARF section.
fn read_uleb128(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut value = 0_u64;
    for index in 0..10 {
        let byte = *bytes
            .get(*cursor)
            .context("truncated DWARF ULEB128 value")?;
        *cursor += 1;
        if index == 9 {
            ensure!(byte & 0xfe == 0, "DWARF ULEB128 value overflows u64");
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("overlong DWARF ULEB128 value")
}

fn skip_sleb128(bytes: &[u8], cursor: &mut usize) -> Result<()> {
    for index in 0..10 {
        let byte = *bytes
            .get(*cursor)
            .context("truncated DWARF SLEB128 value")?;
        *cursor += 1;
        if index == 9 {
            ensure!(
                byte == 0x00 || byte == 0x7f,
                "DWARF SLEB128 value overflows i64"
            );
        }
        if byte & 0x80 == 0 {
            return Ok(());
        }
    }
    bail!("overlong DWARF SLEB128 value")
}

fn llvm_root_language_offset(debug_info: &[u8], debug_abbrev: &[u8]) -> Result<usize> {
    ensure!(
        debug_info.len() >= 16,
        "LLVM DWARF .debug_info section is too short"
    );
    let unit_length = u32::from_le_bytes(
        debug_info[0..4]
            .try_into()
            .context("invalid DWARF32 unit length")?,
    );
    ensure!(
        unit_length != 0 && unit_length != u32::MAX,
        "LLVM DWARF patcher requires a non-empty DWARF32 compile unit"
    );
    let unit_end = 4_usize
        .checked_add(unit_length as usize)
        .context("DWARF compile-unit length overflow")?;
    ensure!(
        unit_end == debug_info.len(),
        "LLVM debug object must contain exactly one complete compile unit"
    );
    let version = u16::from_le_bytes(debug_info[4..6].try_into()?);
    ensure!(
        version == 5,
        "LLVM debug object is not DWARF 5 (version {version})"
    );
    ensure!(
        debug_info[6] == 1,
        "LLVM debug object does not contain a DWARF compile unit"
    );
    ensure!(
        debug_info[7] == 8,
        "LLVM debug object does not use 64-bit addresses"
    );
    let abbrev_offset = u32::from_le_bytes(debug_info[8..12].try_into()?) as usize;
    ensure!(
        abbrev_offset < debug_abbrev.len(),
        "DWARF abbreviation offset is outside .debug_abbrev"
    );

    let mut die_cursor = 12;
    let root_abbrev_code = read_uleb128(debug_info, &mut die_cursor)?;
    ensure!(root_abbrev_code != 0, "DWARF compile unit has no root DIE");

    let mut abbrev_cursor = abbrev_offset;
    let root_attributes = loop {
        let code = read_uleb128(debug_abbrev, &mut abbrev_cursor)?;
        ensure!(code != 0, "root DWARF abbreviation was not found");
        let tag = read_uleb128(debug_abbrev, &mut abbrev_cursor)?;
        let children = *debug_abbrev
            .get(abbrev_cursor)
            .context("truncated DWARF abbreviation children flag")?;
        ensure!(children <= 1, "invalid DWARF abbreviation children flag");
        abbrev_cursor += 1;
        let mut attributes = Vec::new();
        loop {
            let name = read_uleb128(debug_abbrev, &mut abbrev_cursor)?;
            let form = read_uleb128(debug_abbrev, &mut abbrev_cursor)?;
            if name == 0 && form == 0 {
                break;
            }
            ensure!(
                name != 0 && form != 0,
                "malformed DWARF abbreviation attribute terminator"
            );
            if form == 0x21 {
                skip_sleb128(debug_abbrev, &mut abbrev_cursor)?;
            }
            attributes.push((name, form));
        }
        if code == root_abbrev_code {
            ensure!(tag == 0x11, "LLVM root DIE is not DW_TAG_compile_unit");
            break attributes;
        }
    };

    // LLVM 18 emits producer as DW_FORM_strx1 followed by language as
    // DW_FORM_data2. Keep this deliberately strict: if LLVM changes the
    // abbreviation contract, fail closed rather than patching an unknown field.
    ensure!(
        root_attributes.len() >= 2
            && root_attributes[0] == (0x25, 0x25)
            && root_attributes[1] == (0x13, 0x05),
        "LLVM compile-unit attributes no longer match the expected producer/language DWARF forms"
    );
    ensure!(
        root_attributes
            .iter()
            .filter(|(name, _)| *name == 0x13)
            .count()
            == 1,
        "LLVM compile unit must contain exactly one DW_AT_language"
    );
    // DW_FORM_strx1 occupies one byte before DW_AT_language/data2.
    ensure!(
        debug_info.get(die_cursor).is_some(),
        "truncated LLVM compile-unit producer index"
    );
    let language_offset = die_cursor
        .checked_add(1)
        .context("LLVM DW_AT_language offset overflow")?;
    ensure!(
        language_offset
            .checked_add(2)
            .is_some_and(|end| end <= unit_end),
        "truncated LLVM compile-unit DW_AT_language value"
    );
    Ok(language_offset)
}

/// LLVM's DIBuilder C API accepts a closed source-language enum, so it cannot
/// safely be passed DW_LANG_lo_user (0x8000). Replace the known LLVM 18
/// placeholder in the emitted DWARF32 v5 compile-unit DIE with the standard
/// user-language value, refusing unknown section layouts or prior mutations.
pub fn patch_llvm_debug_language(path: &Path) -> Result<()> {
    use object::{BinaryFormat, Object as _, ObjectSection as _};

    let mut bytes =
        fs::read(path).with_context(|| format!("read LLVM debug object {}", path.display()))?;
    let (file_offset, file_size, mut debug_info, debug_abbrev) = {
        let object = object::File::parse(bytes.as_slice())
            .with_context(|| format!("parse LLVM debug object {}", path.display()))?;
        ensure!(
            object.format() == BinaryFormat::Elf && object.is_little_endian(),
            "LLVM debug language patcher supports only little-endian ELF objects"
        );
        let info = object
            .section_by_name(".debug_info")
            .context("LLVM object has no .debug_info section")?;
        let (offset, size) = info
            .file_range()
            .context("LLVM .debug_info section has no file range")?;
        let info_data = info.data()?.to_vec();
        ensure!(
            size == info_data.len() as u64,
            "compressed LLVM .debug_info sections are not supported by the language patcher"
        );
        let abbrev_data = object
            .section_by_name(".debug_abbrev")
            .context("LLVM object has no .debug_abbrev section")?
            .data()?
            .to_vec();
        (offset, size, info_data, abbrev_data)
    };
    patch_llvm_debug_info_language(&mut debug_info, &debug_abbrev)?;

    let start = usize::try_from(file_offset).context("ELF .debug_info file offset overflow")?;
    let end = start
        .checked_add(usize::try_from(file_size).context("ELF .debug_info size overflow")?)
        .context("ELF .debug_info file range overflow")?;
    ensure!(
        end <= bytes.len() && debug_info.len() == end - start,
        "ELF .debug_info file range does not match the emitted section"
    );
    bytes[start..end].copy_from_slice(&debug_info);
    fs::write(path, bytes)
        .with_context(|| format!("write patched LLVM DWARF language in {}", path.display()))?;
    Ok(())
}

fn patch_llvm_debug_info_language(debug_info: &mut [u8], debug_abbrev: &[u8]) -> Result<()> {
    let language_offset = llvm_root_language_offset(debug_info, debug_abbrev)?;
    let current_language = u16::from_le_bytes(
        debug_info[language_offset..language_offset + 2]
            .try_into()
            .context("invalid LLVM DW_AT_language encoding")?,
    );
    ensure!(
        current_language == LLVM_DWARF_C89_LANGUAGE,
        "unexpected LLVM DW_AT_language placeholder 0x{current_language:04x}"
    );
    let patched_language =
        u16::try_from(OGMA_DWARF_LANGUAGE).context("Ogma DWARF language code exceeds data2")?;
    debug_info[language_offset..language_offset + 2]
        .copy_from_slice(&patched_language.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod llvm_language_patch_tests {
    use super::*;

    fn fixture() -> (Vec<u8>, Vec<u8>) {
        // DWARF32 v5 compile unit with one root DIE:
        // DW_AT_producer/strx1 followed by DW_AT_language/data2.
        let info = vec![
            12,
            0,
            0,
            0, // unit length (not including this field)
            5,
            0, // DWARF version
            1, // DW_UT_compile
            8, // address size
            0,
            0,
            0,
            0, // abbreviation offset
            1, // root abbreviation code
            0, // producer string index
            LLVM_DWARF_C89_LANGUAGE as u8,
            0, // language data2 high byte
        ];
        let abbrev = vec![
            1, 0x11, 1, // abbreviation 1: DW_TAG_compile_unit, has children
            0x25, 0x25, // DW_AT_producer, DW_FORM_strx1
            0x13, 0x05, // DW_AT_language, DW_FORM_data2
            0, 0, // end of abbreviation attributes
            0, // end of abbreviation table
        ];
        (info, abbrev)
    }

    #[test]
    fn llvm_source_paths_keep_the_compile_directory_from_duplicating_the_full_name() {
        assert_eq!(
            llvm_source_file_parts("././benchmarks/dual-backend/sources/branch.js").unwrap(),
            (
                String::new(),
                "benchmarks/dual-backend/sources/branch.js".to_owned()
            )
        );
        assert_eq!(
            llvm_source_file_parts(".\\.\\benchmarks\\dual-backend\\sources\\branch.js").unwrap(),
            (
                String::new(),
                "benchmarks/dual-backend/sources/branch.js".to_owned()
            )
        );
        assert_eq!(
            llvm_source_file_parts("branch.js").unwrap(),
            (String::new(), "branch.js".to_owned())
        );
        assert!(llvm_source_file_parts("././").is_err());
    }

    #[test]
    fn llvm_c89_enum_uses_the_documented_c_discriminant_and_dwarf_code() {
        // The C API enum discriminant is zero; LLVM maps it to DW_LANG_C89
        // (0x0001) when serializing DW_AT_language.
        assert_eq!(
            LLVMDWARFSourceLanguage::LLVMDWARFSourceLanguageC89 as u32,
            0
        );
        assert_eq!(LLVM_DWARF_C89_LANGUAGE, 0x0001);
    }

    #[test]
    fn patches_only_the_root_compile_unit_language_to_the_ogma_user_code() {
        let (mut info, abbrev) = fixture();
        let original_producer_index = info[13];
        patch_llvm_debug_info_language(&mut info, &abbrev).unwrap();
        assert_eq!(u16::from_le_bytes([info[14], info[15]]), 0x8000);
        assert_eq!(info[13], original_producer_index);
    }

    #[test]
    fn refuses_to_patch_an_unexpected_existing_language() {
        let (mut info, abbrev) = fixture();
        info[14..16].copy_from_slice(&0x1234_u16.to_le_bytes());
        let error = patch_llvm_debug_info_language(&mut info, &abbrev).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected LLVM DW_AT_language placeholder")
        );
    }

    #[test]
    fn refuses_an_unrecognized_root_abbreviation_layout() {
        let (info, mut abbrev) = fixture();
        abbrev[6] = 0x06; // DW_FORM_data4 instead of DW_FORM_data2
        let error = llvm_root_language_offset(&info, &abbrev).unwrap_err();
        assert!(error.to_string().contains("attributes no longer match"));
    }

    #[test]
    fn rejects_truncated_or_non_compile_unit_dwarf_headers() {
        let (info, abbrev) = fixture();
        assert!(llvm_root_language_offset(&info[..10], &abbrev).is_err());
        let mut unsupported = info;
        unsupported[6] = 2; // DW_UT_type
        assert!(llvm_root_language_offset(&unsupported, &abbrev).is_err());
    }

    #[test]
    fn rejects_truncated_and_overflowing_uleb128_values() {
        let mut truncated_cursor = 0;
        assert!(read_uleb128(&[0x80], &mut truncated_cursor).is_err());
        let mut overflowing_cursor = 0;
        assert!(
            read_uleb128(
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02],
                &mut overflowing_cursor
            )
            .is_err()
        );
    }
}

fn validate_artifact(record: &DebugArtifact, path: &Path) -> Result<()> {
    let bytes = fs::read(path)
        .with_context(|| format!("read {} for manifest validation", path.display()))?;
    ensure!(
        record.file
            == path
                .file_name()
                .context("artifact path has no filename")?
                .to_string_lossy(),
        "artifact filename mismatch"
    );
    ensure!(
        record.size == bytes.len() as u64,
        "artifact size does not match manifest"
    );
    ensure!(
        record.sha256 == sha256(&bytes),
        "artifact SHA-256 does not match manifest"
    );
    Ok(())
}

fn language_name(language: SourceLanguage) -> &'static str {
    match language {
        SourceLanguage::Javascript => "javascript",
        SourceLanguage::Typescript => "typescript",
        SourceLanguage::Json => "json",
        SourceLanguage::Synthetic => "synthetic",
    }
}

fn source_file_records(
    document: &FunctionDocument,
    repository_root: &Path,
) -> Result<Vec<DebugSourceFile>> {
    document
        .function
        .source_files
        .iter()
        .map(|source| {
            let absolute =
                repository_root.join(source.path.replace('/', std::path::MAIN_SEPARATOR_STR));
            let bytes = fs::read(&absolute)
                .with_context(|| format!("read source file {}", absolute.display()))?;
            let actual_hash = sha256(&bytes);
            if let Some(expected) = &source.sha256 {
                ensure!(
                    expected == &actual_hash,
                    "source SHA-256 mismatch for {}",
                    source.path
                );
            }
            Ok(DebugSourceFile {
                id: source.id.clone(),
                path: source.path.clone(),
                language: language_name(source.language).to_owned(),
                sha256: actual_hash,
            })
        })
        .collect()
}

/// Convert Core IR's zero-based UTF-16 column into DWARF's byte-based, one-based
/// column. Column zero remains DWARF's explicit left-edge value.
pub fn utf16_column_to_dwarf(source: &str, position: SourcePosition) -> Result<u64> {
    ensure!(position.line > 0, "Core IR source lines are one-based");
    let line = source
        .lines()
        .nth((position.line - 1) as usize)
        .with_context(|| format!("source line {} does not exist", position.line))?;
    if position.column == 0 {
        return Ok(0);
    }
    let mut utf16_units = 0_u32;
    let mut byte_offset = 0_usize;
    for character in line.chars() {
        if utf16_units == position.column {
            break;
        }
        let units = character.len_utf16() as u32;
        ensure!(
            utf16_units + units <= position.column,
            "UTF-16 column {} splits a surrogate pair on line {}",
            position.column,
            position.line
        );
        utf16_units += units;
        byte_offset += character.len_utf8();
    }
    ensure!(
        utf16_units == position.column,
        "UTF-16 column {} is past the end of line {}",
        position.column,
        position.line
    );
    Ok(byte_offset as u64 + 1)
}

fn source_position<'a>(
    source: &'a Source,
    files: &'a SourceFileContents<'a>,
) -> Result<SourceLocation<'a>> {
    match source {
        Source::User {
            file,
            start,
            end,
            scope,
            bindings,
            inline_chain,
            ..
        } => {
            let (file, _) = files
                .get(file)
                .context("source map references an unknown file ID")?;
            Ok((
                &file.path,
                *start,
                *end,
                scope.as_deref(),
                bindings,
                inline_chain,
            ))
        }
        Source::Generated { .. } => bail!("generated source has no user-authored source span"),
    }
}

type DwarfRelocationList = Arc<Mutex<Vec<(gimli::SectionId, DwarfRelocation)>>>;
type DwarfSections = Sections<RelocatingWriter>;

#[derive(Clone)]
struct RelocatingWriter {
    inner: EndianVec<LittleEndian>,
    section: gimli::SectionId,
    relocations: DwarfRelocationList,
}

impl RelocatingWriter {
    fn new(section: gimli::SectionId, relocations: DwarfRelocationList) -> Self {
        Self {
            inner: EndianVec::new(LittleEndian),
            section,
            relocations,
        }
    }
}

impl RelocateWriter for RelocatingWriter {
    type Writer = EndianVec<LittleEndian>;

    fn writer(&self) -> &Self::Writer {
        &self.inner
    }
    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.inner
    }

    fn relocate(&mut self, relocation: DwarfRelocation) {
        self.relocations
            .lock()
            .expect("DWARF relocation lock poisoned")
            .push((self.section, relocation));
    }
}

fn make_sections() -> (DwarfSections, DwarfRelocationList) {
    let relocations = Arc::new(Mutex::new(Vec::new()));
    let mut sections = Sections::new(RelocatingWriter::new(
        gimli::SectionId::DebugAbbrev,
        relocations.clone(),
    ));
    sections.debug_abbrev.0.section = gimli::SectionId::DebugAbbrev;
    sections.debug_info.0.section = gimli::SectionId::DebugInfo;
    sections.debug_line.0.section = gimli::SectionId::DebugLine;
    sections.debug_line_str.0.section = gimli::SectionId::DebugLineStr;
    sections.debug_ranges.0.section = gimli::SectionId::DebugRanges;
    sections.debug_rnglists.0.section = gimli::SectionId::DebugRngLists;
    sections.debug_loc.0.section = gimli::SectionId::DebugLoc;
    sections.debug_loclists.0.section = gimli::SectionId::DebugLocLists;
    sections.debug_str.0.section = gimli::SectionId::DebugStr;
    sections.debug_frame.0.section = gimli::SectionId::DebugFrame;
    sections.eh_frame.0.section = gimli::SectionId::EhFrame;
    (sections, relocations)
}

fn add_debug_section(
    object: &mut Object<'_>,
    dwarf_id: gimli::SectionId,
    data: Vec<u8>,
    section_map: &mut HashMap<gimli::SectionId, object::write::SectionId>,
) {
    if data.is_empty() {
        return;
    }
    let id = object.add_section(
        Vec::new(),
        dwarf_id.name().as_bytes().to_vec(),
        SectionKind::Debug,
    );
    object.set_section_data(id, data, 1);
    section_map.insert(dwarf_id, id);
}

fn emit_dwarf_object(
    output: &Path,
    symbol_name: &str,
    sections: DwarfSections,
    relocations: DwarfRelocationList,
) -> Result<Vec<String>> {
    let mut object = Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let mut section_map = HashMap::new();
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugAbbrev,
        sections.debug_abbrev.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugInfo,
        sections.debug_info.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugLine,
        sections.debug_line.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugLineStr,
        sections.debug_line_str.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugRanges,
        sections.debug_ranges.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugRngLists,
        sections.debug_rnglists.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugLoc,
        sections.debug_loc.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugLocLists,
        sections.debug_loclists.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugStr,
        sections.debug_str.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::DebugFrame,
        sections.debug_frame.0.inner.into_vec(),
        &mut section_map,
    );
    add_debug_section(
        &mut object,
        gimli::SectionId::EhFrame,
        sections.eh_frame.0.inner.into_vec(),
        &mut section_map,
    );

    let symbol = object.add_symbol(Symbol {
        name: symbol_name.as_bytes().to_vec(),
        value: 0,
        // This is an undefined relocation target. The defining code object owns
        // the final symbol size and address.
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Undefined,
        flags: SymbolFlags::None,
    });

    let mut debug_names = Vec::new();
    for (dwarf_section, relocation) in relocations
        .lock()
        .expect("DWARF relocation lock poisoned")
        .iter()
    {
        let section = *section_map.get(dwarf_section).with_context(|| {
            format!("DWARF relocation references missing section {dwarf_section:?}")
        })?;
        let target = match relocation.target {
            DwarfRelocationTarget::Symbol(0) => symbol,
            DwarfRelocationTarget::Section(target) => {
                let target_section = *section_map.get(&target).with_context(|| {
                    format!("DWARF relocation references missing target section {target:?}")
                })?;
                object.section_symbol(target_section)
            }
            other => bail!("unsupported DWARF relocation target {other:?}"),
        };
        ensure!(
            matches!(relocation.size, 4 | 8),
            "unsupported DWARF relocation width {}",
            relocation.size
        );
        object
            .add_relocation(
                section,
                Relocation {
                    offset: relocation.offset as u64,
                    symbol: target,
                    addend: relocation.addend,
                    flags: RelocationFlags::Generic {
                        kind: RelocationKind::Absolute,
                        encoding: RelocationEncoding::Generic,
                        size: relocation.size * 8,
                    },
                },
            )
            .context("add DWARF relocation")?;
    }
    debug_names.extend(section_map.keys().map(|section| section.name().to_owned()));
    fs::write(
        output,
        object
            .write()
            .context("serialize DWARF relocatable object")?,
    )
    .with_context(|| format!("write {}", output.display()))?;
    Ok(debug_names)
}

/// Emit a DWARF 5 sidecar object from actual Cranelift machine-code ranges.
pub fn emit_cranelift_dwarf(
    output: &Path,
    function: &NativeFunction,
    document: &FunctionDocument,
    ranges: &[NativeCodeRange],
    code_size: u32,
    repository_root: &Path,
) -> Result<(Vec<DebugSourceRange>, Vec<DebugGeneratedRange>)> {
    ensure!(code_size > 0, "native function has empty machine code");
    ensure!(!ranges.is_empty(), "Cranelift source map is empty");

    let mut files = HashMap::<String, (&SourceFile, String)>::new();
    for file in &document.function.source_files {
        let path = repository_root.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("read source file {}", path.display()))?;
        files.insert(file.id.clone(), (file, contents));
    }

    let mut debug_ranges = Vec::new();
    let mut generated_ranges = Vec::new();
    let mut line_rows = BTreeMap::<u32, (FileId, u64, u64)>::new();
    let mut file_ids = HashMap::<String, FileId>::new();

    let first_file = document
        .function
        .source_files
        .first()
        .context("Core IR function has no source files")?;
    let first_path = Path::new(&first_file.path);
    let primary_name = first_path
        .file_name()
        .context("source path has no filename")?
        .to_string_lossy()
        .into_owned();
    let primary_directory = first_path
        .parent()
        .unwrap_or(Path::new("."))
        .to_string_lossy()
        .replace('\\', "/");
    let encoding = Encoding {
        format: gimli::Format::Dwarf32,
        version: 5,
        address_size: 8,
    };
    let mut line_program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::String(b".".to_vec()),
        Some(LineString::String(primary_directory.as_bytes().to_vec())),
        LineString::String(primary_name.as_bytes().to_vec()),
        None,
    );
    let primary_id = line_program
        .files()
        .next()
        .map(|(id, _, _)| id)
        .context("DWARF line program has no primary source file")?;
    file_ids.insert(first_file.id.clone(), primary_id);

    for file in document.function.source_files.iter().skip(1) {
        let path = Path::new(&file.path);
        let filename = path
            .file_name()
            .context("source path has no filename")?
            .to_string_lossy()
            .into_owned();
        let directory = path
            .parent()
            .unwrap_or(Path::new("."))
            .to_string_lossy()
            .replace('\\', "/");
        let directory_id = line_program.add_directory(LineString::String(directory.into_bytes()));
        let id = line_program.add_file(
            LineString::String(filename.into_bytes()),
            directory_id,
            None,
        );
        file_ids.insert(file.id.clone(), id);
    }

    for range in ranges {
        if let Source::Generated {
            reason,
            scope,
            bindings,
            inline_chain,
            ..
        } = &range.source
        {
            ensure!(
                !reason.trim().is_empty(),
                "generated source range has no reason"
            );
            for frame in inline_chain {
                let (_, frame_contents) = files.get(&frame.file).with_context(|| {
                    format!(
                        "generated inline frame references unknown source file {}",
                        frame.file
                    )
                })?;
                utf16_column_to_dwarf(frame_contents, frame.start)?;
                utf16_column_to_dwarf(frame_contents, frame.end)?;
            }
            generated_ranges.push(DebugGeneratedRange {
                start: Some(range.start),
                end: Some(range.end),
                source_id: range.source_id.clone(),
                reason: reason.clone(),
                scope: scope.clone(),
                bindings: bindings.clone(),
                inline_chain: inline_chain.clone(),
            });
            // DWARF line 0 explicitly marks compiler/backend-generated code.
            // Do not let an earlier user row's line number bleed into this range.
            line_rows.insert(range.start, (primary_id, 0, 0));
            continue;
        }
        let (path, start, end, scope, bindings, inline_chain) =
            source_position(&range.source, &files)?;
        let Source::User { file, .. } = &range.source else {
            unreachable!()
        };
        let file_id = *file_ids
            .get(file)
            .context("source file is absent from DWARF line table")?;
        let source_contents = &files.get(file).context("source file content is missing")?.1;
        for frame in inline_chain {
            let (_, frame_contents) = files.get(&frame.file).with_context(|| {
                format!("inline frame references unknown source file {}", frame.file)
            })?;
            utf16_column_to_dwarf(frame_contents, frame.start)?;
            utf16_column_to_dwarf(frame_contents, frame.end)?;
        }
        let column = utf16_column_to_dwarf(source_contents, start)?;
        let end_column = utf16_column_to_dwarf(source_contents, end)?;
        debug_ranges.push(DebugSourceRange {
            start: Some(range.start),
            end: Some(range.end),
            source_id: range.source_id.clone(),
            file_id: file.clone(),
            path: path.to_owned(),
            line: start.line,
            column_utf16: start.column,
            dwarf_column: column,
            end_line: end.line,
            end_column_utf16: end.column,
            end_column_dwarf: end_column,
            scope: scope.map(str::to_owned),
            bindings: bindings.to_vec(),
            inline_chain: inline_chain.to_vec(),
        });
        line_rows.insert(range.start, (file_id, u64::from(start.line), column));
    }

    ensure!(
        !line_rows.is_empty(),
        "no user source ranges were available for DWARF line table"
    );
    line_program.begin_sequence(Some(Address::Symbol {
        symbol: 0,
        addend: 0,
    }));
    for (offset, (file, line, column)) in line_rows {
        ensure!(
            offset < code_size,
            "DWARF row starts past the end of the native function"
        );
        line_program.set_address(Address::Symbol {
            symbol: 0,
            addend: i64::from(offset),
        });
        let row = line_program.row();
        row.file = file;
        row.line = line;
        row.column = column;
        row.is_statement = line > 0;
        line_program.generate_row();
    }
    line_program.end_sequence(u64::from(code_size));

    let (mut sections, relocations) = make_sections();
    let mut dwarf = DwarfUnit::new(encoding);
    dwarf.unit.line_program = line_program;
    let root = dwarf.unit.root();
    {
        let cu = dwarf.unit.get_mut(root);
        cu.set(
            constants::DW_AT_name,
            AttributeValue::String(first_file.path.as_bytes().to_vec()),
        );
        cu.set(
            constants::DW_AT_comp_dir,
            AttributeValue::String(b".".to_vec()),
        );
        cu.set(
            constants::DW_AT_producer,
            AttributeValue::String(b"Ogma OGM-69 Cranelift debug emitter".to_vec()),
        );
        cu.set(
            constants::DW_AT_language,
            AttributeValue::Language(DW_LANG_lo_user),
        );
    }
    let first_source_range = debug_ranges.first().context("no first source range")?;
    let declaration_file = *file_ids
        .get(&first_source_range.file_id)
        .context("DWARF declaration file is missing from the line table")?;
    let subprogram = dwarf.unit.add(root, constants::DW_TAG_subprogram);
    {
        let entry = dwarf.unit.get_mut(subprogram);
        entry.set(
            constants::DW_AT_name,
            AttributeValue::String(function.name.as_bytes().to_vec()),
        );
        entry.set(
            constants::DW_AT_linkage_name,
            AttributeValue::String(function.symbol.as_bytes().to_vec()),
        );
        entry.set(
            constants::DW_AT_decl_file,
            AttributeValue::FileIndex(Some(declaration_file)),
        );
        entry.set(
            constants::DW_AT_decl_line,
            AttributeValue::Udata(u64::from(first_source_range.line)),
        );
        entry.set(
            constants::DW_AT_decl_column,
            AttributeValue::Udata(first_source_range.dwarf_column),
        );
        entry.set(constants::DW_AT_external, AttributeValue::Flag(true));
        entry.set(
            constants::DW_AT_low_pc,
            AttributeValue::Address(Address::Symbol {
                symbol: 0,
                addend: 0,
            }),
        );
        entry.set(
            constants::DW_AT_high_pc,
            AttributeValue::Udata(u64::from(code_size)),
        );
    }
    dwarf
        .write(&mut sections)
        .context("write DWARF 5 sections")?;
    emit_dwarf_object(output, &function.symbol, sections, relocations)?;

    Ok((debug_ranges, generated_ranges))
}

/// Map Core IR source entries into distinct user and compiler-generated records.
pub fn ranges_from_core_ir(
    function: &NativeFunction,
    document: &FunctionDocument,
    repository_root: &Path,
) -> Result<(Vec<DebugSourceRange>, Vec<DebugGeneratedRange>)> {
    let mut files = HashMap::<String, (&SourceFile, String)>::new();
    for file in &document.function.source_files {
        let path = repository_root.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("read source file {}", path.display()))?;
        files.insert(file.id.clone(), (file, contents));
    }

    let mut user_ranges = Vec::new();
    let mut generated_ranges = Vec::new();
    for entry in &function.source_map {
        match &entry.source {
            Source::User { file, .. } => {
                let (path, start, end, scope, bindings, inline_chain) =
                    source_position(&entry.source, &files)
                        .with_context(|| format!("source-map entry {}", entry.id))?;
                let source_contents = &files.get(file).context("source file content is missing")?.1;
                for frame in inline_chain {
                    let (_, frame_contents) = files.get(&frame.file).with_context(|| {
                        format!("inline frame references unknown source file {}", frame.file)
                    })?;
                    utf16_column_to_dwarf(frame_contents, frame.start)?;
                    utf16_column_to_dwarf(frame_contents, frame.end)?;
                }
                user_ranges.push(DebugSourceRange {
                    start: None,
                    end: None,
                    source_id: entry.id.clone(),
                    file_id: file.clone(),
                    path: path.to_owned(),
                    line: start.line,
                    column_utf16: start.column,
                    dwarf_column: utf16_column_to_dwarf(source_contents, start)?,
                    end_line: end.line,
                    end_column_utf16: end.column,
                    end_column_dwarf: utf16_column_to_dwarf(source_contents, end)?,
                    scope: scope.map(str::to_owned),
                    bindings: bindings.to_vec(),
                    inline_chain: inline_chain.to_vec(),
                });
            }
            Source::Generated {
                reason,
                scope,
                bindings,
                inline_chain,
                ..
            } => {
                ensure!(
                    !reason.trim().is_empty(),
                    "generated source entry has no reason"
                );
                for frame in inline_chain {
                    let (_, frame_contents) = files.get(&frame.file).with_context(|| {
                        format!(
                            "generated inline frame references unknown source file {}",
                            frame.file
                        )
                    })?;
                    utf16_column_to_dwarf(frame_contents, frame.start)?;
                    utf16_column_to_dwarf(frame_contents, frame.end)?;
                }
                generated_ranges.push(DebugGeneratedRange {
                    start: None,
                    end: None,
                    source_id: entry.id.clone(),
                    reason: reason.clone(),
                    scope: scope.clone(),
                    bindings: bindings.clone(),
                    inline_chain: inline_chain.clone(),
                });
            }
        }
    }
    ensure!(!user_ranges.is_empty(), "Core IR has no user source ranges");
    Ok((user_ranges, generated_ranges))
}

/// Inputs for a versioned native debug manifest.
pub struct NativeDebugBuild<'a> {
    pub backend: &'a str,
    pub revision: &'a str,
    pub compiler: &'a str,
    pub abi: NativeAbiVersion,
    pub code_path: &'a Path,
    pub debug_path: &'a Path,
    pub executable_path: &'a Path,
    pub symbols_path: &'a Path,
    pub function: &'a NativeFunction,
    pub document: &'a FunctionDocument,
    pub source_ranges: Vec<DebugSourceRange>,
    pub generated_ranges: Vec<DebugGeneratedRange>,
    pub repository_root: &'a Path,
    pub capabilities: DebugCapabilities,
}

/// Construct the manifest after native and split post-mortem artifacts have been emitted.
pub fn build_manifest(build: NativeDebugBuild<'_>) -> Result<NativeDebugManifest> {
    let source_files = source_file_records(build.document, build.repository_root)?;
    ensure!(
        !build.revision.is_empty(),
        "source revision must not be empty"
    );
    Ok(NativeDebugManifest {
        format: NATIVE_DEBUG_FORMAT.to_owned(),
        version: NATIVE_DEBUG_VERSION.to_owned(),
        backend: build.backend.to_owned(),
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
        source_revision: build.revision.to_owned(),
        compiler: build.compiler.to_owned(),
        core_ir_contract: "ogma.core-ir/1.0.0".to_owned(),
        native_abi: build.abi,
        optimization_profile: "native-speed; DWARF 5; split post-mortem symbols".to_owned(),
        release_profile: HYBRID_NATIVE_RELEASE_PROFILE_ID.to_owned(),
        dwarf_version: 5,
        dwarf_language: "DW_LANG_lo_user (Ogma ECMAScript/TypeScript)".to_owned(),
        function_id: build.function.id.clone(),
        function_name: build.function.name.clone(),
        linkage_name: build.function.symbol.clone(),
        code: artifact(build.code_path)?,
        debug: artifact(build.debug_path)?,
        linked_executable: artifact(build.executable_path)?,
        postmortem_symbols: artifact(build.symbols_path)?,
        source_files,
        source_ranges: build.source_ranges,
        generated_ranges: build.generated_ranges,
        capabilities: build.capabilities,
    })
}

pub fn write_manifest(path: &Path, manifest: &NativeDebugManifest) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest).context("serialize native debug manifest")?;
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hybrid_native_release_profile_fixture() -> JsonValue {
        json!({
            "profiles": [{
                "id": HYBRID_NATIVE_RELEASE_PROFILE_ID,
                "buildMode": "release",
                "executionBackend": "hybrid-native",
                "tooling": {
                    "debuggerApi": false,
                    "interpreterHooks": false,
                    "dapTransport": false,
                    "inspector": false,
                    "inspectorUi": false,
                    "repl": false,
                    "profilerHooks": false,
                    "hotReload": false
                },
                "metadata": {
                    "sourceDebugMetadata": "stripped",
                    "sourceMaps": "external",
                    "debugSymbols": "external",
                    "crashArtifacts": "external"
                },
                "rustBuild": { "debug": true, "strip": "debuginfo" },
                "aotBuild": {
                    "enabled": true,
                    "optimization": "aggressive",
                    "debugInfo": "full",
                    "symbols": "external"
                },
                "excludeComponents": [
                    "debugger-api",
                    "interpreter-debug-hooks",
                    "dap-transport",
                    "runtime-inspector",
                    "inspector-ui",
                    "repl",
                    "profiler-hooks",
                    "hot-reload"
                ],
                "featureFlags": [
                    "execution.native-aot",
                    "execution.native-root-maps"
                ]
            }]
        })
    }

    #[test]
    fn hybrid_native_release_profile_disables_interactive_tools_and_keeps_external_symbols() {
        let evidence = validate_hybrid_native_release_profile_document(
            &hybrid_native_release_profile_fixture(),
        )
        .unwrap();
        assert_eq!(evidence["id"], HYBRID_NATIVE_RELEASE_PROFILE_ID);
        assert!(!evidence["interactive_debugger"].as_bool().unwrap());
        assert!(!evidence["dap_transport"].as_bool().unwrap());
        assert_eq!(evidence["source_debug_metadata"], "stripped");
        assert_eq!(evidence["debug_symbols"], "external");
        assert_eq!(evidence["crash_artifacts"], "external");
        assert_eq!(evidence["aot_debug_info"], "full");
        assert_eq!(evidence["aot_symbols"], "external");
        assert!(evidence["policy_verified"].as_bool().unwrap());
    }

    #[test]
    fn hybrid_native_release_profile_rejects_enabled_dap_transport() {
        let mut profile = hybrid_native_release_profile_fixture();
        profile["profiles"][0]["tooling"]["dapTransport"] = json!(true);
        assert!(
            validate_hybrid_native_release_profile_document(&profile)
                .unwrap_err()
                .to_string()
                .contains("dapTransport")
        );
    }

    #[test]
    fn hybrid_native_release_profile_rejects_embedded_aot_symbols() {
        let mut profile = hybrid_native_release_profile_fixture();
        profile["profiles"][0]["aotBuild"]["symbols"] = json!("embedded");
        assert!(
            validate_hybrid_native_release_profile_document(&profile)
                .unwrap_err()
                .to_string()
                .contains("external AOT symbols")
        );
    }

    #[test]
    fn utf16_columns_are_converted_to_one_based_utf8_columns() {
        let source = "aé😀z";
        assert_eq!(
            utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 0 }).unwrap(),
            0
        );
        assert_eq!(
            utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 1 }).unwrap(),
            2
        );
        assert_eq!(
            utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 2 }).unwrap(),
            4
        );
        assert_eq!(
            utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 4 }).unwrap(),
            8
        );
    }

    #[test]
    fn utf16_columns_reject_surrogate_splits_and_out_of_range_positions() {
        let source = "a😀z";
        assert!(utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 2 }).is_err());
        assert!(utf16_column_to_dwarf(source, SourcePosition { line: 1, column: 9 }).is_err());
    }

    #[test]
    fn source_range_manifest_preserves_inline_provenance_without_reinterpreting_it() {
        let range = DebugSourceRange {
            start: Some(4),
            end: Some(8),
            source_id: "instruction-1".to_owned(),
            file_id: "source-1".to_owned(),
            path: "src/example.ts".to_owned(),
            line: 3,
            column_utf16: 2,
            dwarf_column: 3,
            end_line: 3,
            end_column_utf16: 6,
            end_column_dwarf: 7,
            scope: Some("scope-1".to_owned()),
            bindings: vec!["binding-1".to_owned()],
            inline_chain: vec![SourceFrame {
                function: "inlinedFunction".to_owned(),
                file: "source-2".to_owned(),
                start: SourcePosition { line: 8, column: 1 },
                end: SourcePosition { line: 8, column: 5 },
            }],
        };
        let value = serde_json::to_value(range).unwrap();
        assert_eq!(value["inline_chain"][0]["function"], "inlinedFunction");
        assert_eq!(value["inline_chain"][0]["file"], "source-2");
        assert_eq!(value["inline_chain"][0]["start"]["column"], 1);
        assert_eq!(value["inline_chain"][0]["end"]["column"], 5);
    }

    #[test]
    fn generated_ranges_record_reason_without_inventing_a_user_file_or_line() {
        let range = DebugGeneratedRange {
            start: Some(12),
            end: Some(16),
            source_id: "generated-1".to_owned(),
            reason: "lowering-generated conversion".to_owned(),
            scope: Some("scope-1".to_owned()),
            bindings: vec!["binding-1".to_owned()],
            inline_chain: Vec::new(),
        };
        let value = serde_json::to_value(range).unwrap();
        assert_eq!(value["reason"], "lowering-generated conversion");
        assert_eq!(value["start"], 12);
        assert_eq!(value["end"], 16);
        assert!(value.get("file_id").is_none());
        assert!(value.get("line").is_none());
    }

    #[test]
    fn native_debug_manifest_rejects_tampered_artifact_bytes() {
        let directory = std::env::temp_dir().join(format!("ogm69-manifest-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let code = directory.join("code.o");
        let debug = directory.join("debug.o");
        fs::write(&code, b"code").unwrap();
        fs::write(&debug, b"debug").unwrap();
        let code_record = DebugArtifact {
            file: "code.o".to_owned(),
            size: 4,
            sha256: sha256(b"code"),
            sections: Vec::new(),
        };
        let debug_record = DebugArtifact {
            file: "debug.o".to_owned(),
            size: 5,
            sha256: sha256(b"debug"),
            sections: Vec::new(),
        };
        fs::write(&debug, b"tampered").unwrap();
        assert!(validate_artifact(&debug_record, &debug).is_err());
        validate_artifact(&code_record, &code).unwrap();
        let _ = fs::remove_dir_all(directory);
    }
}

use super::NativeType;
use inkwell::{
    builder::Builder,
    context::{AsContextRef, Context},
    module::{FlagBehavior, Module},
    values::{AsValueRef, FunctionValue, PointerValue},
};
use llvm_sys::{
    core::{LLVMGetFirstInstruction, LLVMSetCurrentDebugLocation2},
    debuginfo::{
        LLVMCreateDIBuilder, LLVMDIBuilderCreateAutoVariable, LLVMDIBuilderCreateBasicType,
        LLVMDIBuilderCreateCompileUnit, LLVMDIBuilderCreateDebugLocation,
        LLVMDIBuilderCreateExpression, LLVMDIBuilderCreateFile, LLVMDIBuilderCreateFunction,
        LLVMDIBuilderCreateLexicalBlockFile, LLVMDIBuilderCreateParameterVariable,
        LLVMDIBuilderCreateSubroutineType, LLVMDIBuilderFinalize, LLVMDIBuilderInsertDbgValueAtEnd,
        LLVMDIBuilderInsertDbgValueBefore, LLVMDIBuilderInsertDeclareAtEnd, LLVMDWARFEmissionKind,
        LLVMDWARFSourceLanguage, LLVMDebugMetadataVersion, LLVMDisposeDIBuilder, LLVMSetSubprogram,
    },
    prelude::{LLVMContextRef, LLVMDIBuilderRef, LLVMMetadataRef},
};

/// LLVM DIBuilder wrapper using DW_LANG_lo_user for JavaScript/TypeScript source.
/// Source-language identity remains explicit in the Ogma manifest as well.
pub struct LlvmDebugInfo {
    builder: LLVMDIBuilderRef,
    context: LLVMContextRef,
    compile_unit: LLVMMetadataRef,
    subprogram: LLVMMetadataRef,
    primary_file: LLVMMetadataRef,
    file_by_id: HashMap<String, LLVMMetadataRef>,
    file_contents: HashMap<String, String>,
    finalized: bool,
}

impl LlvmDebugInfo {
    pub fn attach<'ctx>(
        context: &'ctx Context,
        module: &Module<'ctx>,
        native_function_value: FunctionValue<'ctx>,
        function: &NativeFunction,
        document: &FunctionDocument,
        repository_root: &Path,
    ) -> Result<Self> {
        ensure!(
            !document.function.source_files.is_empty(),
            "LLVM debug metadata requires at least one source file"
        );
        let debug_builder = unsafe { LLVMCreateDIBuilder(module.as_mut_ptr()) };
        ensure!(!debug_builder.is_null(), "LLVM failed to create DIBuilder");

        let result = (|| {
            let mut file_by_id = HashMap::new();
            let mut file_contents = HashMap::new();
            for source in &document.function.source_files {
                let absolute =
                    repository_root.join(source.path.replace('/', std::path::MAIN_SEPARATOR_STR));
                let contents = fs::read_to_string(&absolute)
                    .with_context(|| format!("read LLVM debug source {}", absolute.display()))?;
                // Keep DIFile.directory empty and store the complete
                // repository-relative path in the filename. LLVM derives both
                // DW_AT_comp_dir and the line-table directory from DIFile, so
                // splitting the same parent into both fields duplicates it.
                let (directory, filename) = llvm_source_file_parts(&source.path)
                    .with_context(|| format!("normalize LLVM debug source {}", source.path))?;
                let file = unsafe {
                    LLVMDIBuilderCreateFile(
                        debug_builder,
                        filename.as_ptr().cast(),
                        filename.len(),
                        directory.as_ptr().cast(),
                        directory.len(),
                    )
                };
                ensure!(
                    !file.is_null(),
                    "LLVM failed to create DIFile for {}",
                    source.path
                );
                file_by_id.insert(source.id.clone(), file);
                file_contents.insert(source.id.clone(), contents);
            }

            let primary_source = document
                .function
                .source_files
                .first()
                .context("LLVM primary source file is missing")?;
            let primary_file = *file_by_id
                .get(&primary_source.id)
                .context("LLVM primary source DIFile is missing")?;
            let version = unsafe { LLVMDebugMetadataVersion() };
            module.add_basic_value_flag(
                "Debug Info Version",
                FlagBehavior::Warning,
                context.i32_type().const_int(u64::from(version), false),
            );
            module.add_basic_value_flag(
                "Dwarf Version",
                FlagBehavior::Warning,
                context.i32_type().const_int(5, false),
            );
            let producer = b"Ogma OGM-69 LLVM debug emitter";
            let empty = b"";
            let compile_unit = unsafe {
                LLVMDIBuilderCreateCompileUnit(
                    debug_builder,
                    LLVMDWARFSourceLanguage::LLVMDWARFSourceLanguageC89,
                    primary_file,
                    producer.as_ptr().cast(),
                    producer.len(),
                    1,
                    empty.as_ptr().cast(),
                    0,
                    0,
                    empty.as_ptr().cast(),
                    0,
                    LLVMDWARFEmissionKind::LLVMDWARFEmissionKindFull,
                    0,
                    1,
                    0,
                    empty.as_ptr().cast(),
                    0,
                    empty.as_ptr().cast(),
                    0,
                )
            };
            ensure!(
                !compile_unit.is_null(),
                "LLVM failed to create Ogma DWARF compile unit"
            );

            let return_type = create_llvm_debug_type(debug_builder, function.return_type)?;
            let mut parameter_types = vec![return_type];
            for parameter in &function.parameters {
                parameter_types.push(create_llvm_debug_type(debug_builder, parameter.value_type)?);
            }
            let function_type = unsafe {
                LLVMDIBuilderCreateSubroutineType(
                    debug_builder,
                    primary_file,
                    parameter_types.as_mut_ptr(),
                    u32::try_from(parameter_types.len())
                        .context("too many LLVM debug parameter types")?,
                    0,
                )
            };
            ensure!(
                !function_type.is_null(),
                "LLVM failed to create DISubroutineType"
            );

            let first_user_span = function
                .source_map
                .iter()
                .find_map(|entry| match &entry.source {
                    Source::User { file, start, .. } => Some((file, *start)),
                    Source::Generated { .. } => None,
                })
                .context("LLVM debug function has no user source span")?;
            let debug_file = *file_by_id
                .get(first_user_span.0)
                .context("LLVM debug function source file is missing")?;
            let linkage = function.symbol.as_bytes();
            let name = function.name.as_bytes();
            let subprogram = unsafe {
                LLVMDIBuilderCreateFunction(
                    debug_builder,
                    compile_unit,
                    name.as_ptr().cast(),
                    name.len(),
                    linkage.as_ptr().cast(),
                    linkage.len(),
                    debug_file,
                    first_user_span.1.line,
                    function_type,
                    0,
                    1,
                    first_user_span.1.line,
                    0,
                    1,
                )
            };
            ensure!(!subprogram.is_null(), "LLVM failed to create DISubprogram");
            unsafe {
                LLVMSetSubprogram(native_function_value.as_value_ref(), subprogram);
            }

            let mut info = Self {
                builder: debug_builder,
                context: context.as_ctx_ref(),
                compile_unit,
                subprogram,
                primary_file,
                file_by_id,
                file_contents,
                finalized: false,
            };

            info.emit_parameter_locations(native_function_value, function, document)?;
            Ok(info)
        })();

        match result {
            Ok(info) => Ok(info),
            Err(error) => {
                unsafe {
                    LLVMDIBuilderFinalize(debug_builder);
                    LLVMDisposeDIBuilder(debug_builder);
                }
                Err(error)
            }
        }
    }

    fn emit_parameter_locations(
        &mut self,
        native_function_value: FunctionValue,
        function: &NativeFunction,
        document: &FunctionDocument,
    ) -> Result<()> {
        let first_source = function
            .source_map
            .iter()
            .find(|entry| matches!(entry.source, Source::User { .. }))
            .context("LLVM parameter locations require at least one source span")?;
        let location = self.location(&first_source.source)?;
        let Source::User { file, start, .. } = &first_source.source else {
            unreachable!("first LLVM debug source must be user-authored")
        };
        let parameter_file = *self
            .file_by_id
            .get(file)
            .with_context(|| format!("LLVM parameter source file {file} is missing"))?;
        let entry_block = native_function_value
            .get_first_basic_block()
            .context("LLVM function has no entry block for parameter locations")?;
        let first_instruction = unsafe { LLVMGetFirstInstruction(entry_block.as_mut_ptr()) };
        let expression =
            unsafe { LLVMDIBuilderCreateExpression(self.builder, std::ptr::null_mut(), 0) };
        ensure!(
            !expression.is_null(),
            "LLVM failed to create empty DIExpression"
        );

        for (index, parameter) in function.parameters.iter().enumerate() {
            let source_parameter = document
                .function
                .parameters
                .get(index)
                .context("Core IR parameter metadata is incomplete")?;
            if source_parameter.name.is_empty() {
                continue;
            }
            let parameter_value = native_function_value
                .get_nth_param(index as u32)
                .context("LLVM parameter value missing")?;
            let parameter_type = create_llvm_debug_type(self.builder, parameter.value_type)?;
            let name = source_parameter.name.as_bytes();
            let variable = unsafe {
                LLVMDIBuilderCreateParameterVariable(
                    self.builder,
                    self.subprogram,
                    name.as_ptr().cast(),
                    name.len(),
                    u32::try_from(index + 1).context("LLVM parameter index overflow")?,
                    parameter_file,
                    start.line,
                    parameter_type,
                    1,
                    0,
                )
            };
            ensure!(
                !variable.is_null(),
                "LLVM failed to create parameter variable"
            );
            unsafe {
                if first_instruction.is_null() {
                    LLVMDIBuilderInsertDbgValueAtEnd(
                        self.builder,
                        parameter_value.as_value_ref(),
                        variable,
                        expression,
                        location,
                        entry_block.as_mut_ptr(),
                    );
                } else {
                    LLVMDIBuilderInsertDbgValueBefore(
                        self.builder,
                        parameter_value.as_value_ref(),
                        variable,
                        expression,
                        location,
                        first_instruction,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn emit_local_variable_locations(
        &mut self,
        entry_block: inkwell::basic_block::BasicBlock<'_>,
        function: &NativeFunction,
        document: &FunctionDocument,
        binding_slots: &HashMap<String, PointerValue<'_>>,
    ) -> Result<Vec<String>> {
        let mut emitted = Vec::new();
        for native_binding in function
            .stack_bindings
            .iter()
            .filter(|binding| binding.kind == BindingKind::Let)
        {
            let source_binding = document
                .function
                .environment
                .bindings
                .iter()
                .find(|binding| binding.id == native_binding.id)
                .with_context(|| {
                    format!(
                        "Core IR environment is missing local binding {}",
                        native_binding.id
                    )
                })?;
            let source_entry = function
                .source_map
                .iter()
                .find(|entry| {
                    matches!(
                        &entry.source,
                        Source::User { bindings, .. }
                            if bindings.iter().any(|binding| binding == &native_binding.id)
                    )
                })
                .with_context(|| {
                    format!(
                        "native local {} has no user source provenance for DWARF",
                        source_binding.name
                    )
                })?;
            let Source::User { file, start, .. } = &source_entry.source else {
                unreachable!("the selected local source entry must be user-authored");
            };
            let file_ref = *self
                .file_by_id
                .get(file)
                .with_context(|| format!("local variable source file {file} is missing"))?;
            let location = self.location(&source_entry.source)?;
            let ty = create_llvm_debug_type(self.builder, native_binding.value_type)?;
            let name = source_binding.name.as_bytes();
            let variable = unsafe {
                LLVMDIBuilderCreateAutoVariable(
                    self.builder,
                    self.subprogram,
                    name.as_ptr().cast(),
                    name.len(),
                    file_ref,
                    start.line,
                    ty,
                    1,
                    0,
                    64,
                )
            };
            ensure!(
                !variable.is_null(),
                "LLVM failed to create local variable metadata for {}",
                source_binding.name
            );
            let expression =
                unsafe { LLVMDIBuilderCreateExpression(self.builder, std::ptr::null_mut(), 0) };
            ensure!(
                !expression.is_null(),
                "LLVM failed to create a local variable DIExpression"
            );
            let slot = *binding_slots.get(&native_binding.id).with_context(|| {
                format!(
                    "LLVM stack slot is missing for local {}",
                    source_binding.name
                )
            })?;
            let inserted = unsafe {
                LLVMDIBuilderInsertDeclareAtEnd(
                    self.builder,
                    slot.as_value_ref(),
                    variable,
                    expression,
                    location,
                    entry_block.as_mut_ptr(),
                )
            };
            ensure!(
                !inserted.is_null(),
                "LLVM failed to insert dbg.declare for local {}",
                source_binding.name
            );
            emitted.push(source_binding.name.clone());
        }
        Ok(emitted)
    }

    fn location(&mut self, source: &Source) -> Result<LLVMMetadataRef> {
        let Source::User { file, start, .. } = source else {
            // A line-zero row explicitly prevents compiler-generated instructions
            // from inheriting a preceding user source location in the line table.
            let location = unsafe {
                LLVMDIBuilderCreateDebugLocation(
                    self.context,
                    0,
                    0,
                    self.subprogram,
                    std::ptr::null_mut(),
                )
            };
            ensure!(
                !location.is_null(),
                "LLVM failed to create a generated-code DILocation"
            );
            return Ok(location);
        };
        let file_ref = *self
            .file_by_id
            .get(file)
            .with_context(|| format!("LLVM source map references unknown file ID {file}"))?;
        let contents = self
            .file_contents
            .get(file)
            .context("LLVM source file contents missing")?;
        let column = utf16_column_to_dwarf(contents, *start)?;
        let scope = if file_ref == self.primary_file {
            self.subprogram
        } else {
            unsafe {
                LLVMDIBuilderCreateLexicalBlockFile(self.builder, self.subprogram, file_ref, 0)
            }
        };
        // Core IR currently carries inline function/source spans without an
        // explicit caller callsite relation or frame ordering contract. Preserve
        // that provenance in the manifest, but do not fabricate DWARF inlined_at.
        let location = unsafe {
            LLVMDIBuilderCreateDebugLocation(
                self.context,
                start.line,
                u32::try_from(column).context("source column exceeds LLVM limit")?,
                scope,
                std::ptr::null_mut(),
            )
        };
        ensure!(
            !location.is_null(),
            "LLVM failed to create source DILocation"
        );
        Ok(location)
    }

    pub fn set_location(&mut self, builder: &Builder, source: &Source) -> Result<()> {
        let location = self.location(source)?;
        unsafe { LLVMSetCurrentDebugLocation2(builder.as_mut_ptr(), location) };
        Ok(())
    }

    pub fn finalize(&mut self) {
        if !self.finalized {
            unsafe { LLVMDIBuilderFinalize(self.builder) };
            self.finalized = true;
        }
    }
}

impl Drop for LlvmDebugInfo {
    fn drop(&mut self) {
        if !self.builder.is_null() {
            if !self.finalized {
                unsafe { LLVMDIBuilderFinalize(self.builder) };
            }
            unsafe { LLVMDisposeDIBuilder(self.builder) };
            self.builder = std::ptr::null_mut();
        }
    }
}

fn create_llvm_debug_type(
    builder: LLVMDIBuilderRef,
    native_type: NativeType,
) -> Result<LLVMMetadataRef> {
    let (name, size, encoding) = match native_type {
        NativeType::F64 => (b"number".as_slice(), 64_u64, 0x04_u32),
        NativeType::I1 => (b"boolean".as_slice(), 1_u64, 0x02_u32),
        NativeType::GcRef => {
            let name = b"opaque JavaScript reference";
            let value = unsafe {
                llvm_sys::debuginfo::LLVMDIBuilderCreateUnspecifiedType(
                    builder,
                    name.as_ptr().cast(),
                    name.len(),
                )
            };
            ensure!(
                !value.is_null(),
                "LLVM failed to create opaque-reference DIType"
            );
            return Ok(value);
        }
    };
    let value = unsafe {
        LLVMDIBuilderCreateBasicType(builder, name.as_ptr().cast(), name.len(), size, encoding, 0)
    };
    ensure!(!value.is_null(), "LLVM failed to create primitive DIType");
    Ok(value)
}
