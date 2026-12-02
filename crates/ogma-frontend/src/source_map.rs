//! Ingestion of standard Source Map v3 files produced by external transforms.
//!
//! Ogma-owned TypeScript erasure does not use this module: Oxc keeps original
//! TypeScript spans in the same arena. This mapper is only for JavaScript
//! produced by an external transform and its accompanying source map.

use crate::{SourceFile, SourceLanguage, SourcePosition, SourceReference, SourceSpan, sha256_hex};
use serde_json::Value;
use std::fmt;

const MAX_MAP_BYTES: usize = 16 * 1024 * 1024;
const MAX_SOURCES: usize = 4096;
const MAX_MAPPED_LINES: usize = 1_000_000;
const MAX_PATH_BYTES: usize = 4096;

/// Error returned when an external Source Map v3 document is invalid or unsafe to ingest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceMapError {
    message: String,
}

impl SourceMapError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SourceMapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SourceMapError {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MappingSegment {
    generated_column: u32,
    source_index: Option<usize>,
    original_line: u32,
    original_column: u32,
}

/// One original source file named by an external source map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalSourceFile {
    /// Stable identity derived from the normalized workspace-relative path.
    pub id: String,
    /// Normalized workspace-relative POSIX path.
    pub path: String,
    /// Language inferred from the original source extension.
    pub language: SourceLanguage,
    /// SHA-256 of sourcesContent, when supplied by the map.
    pub sha256: Option<String>,
}

impl ExternalSourceFile {
    /// Returns the source identity exposed by diagnostics and debugger metadata.
    pub fn reference(&self) -> SourceReference {
        SourceReference {
            id: self.id.clone(),
            path: self.path.clone(),
            language: self.language,
            sha256: self.sha256.clone(),
        }
    }
}

/// A source span resolved through an external transform map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedSourceSpan {
    /// Original source-file identity and descriptive metadata.
    pub source: SourceReference,
    /// Mapped start (one-based line, zero-based UTF-16 column).
    pub start: SourcePosition,
    /// Mapped exclusive end (one-based line, zero-based UTF-16 column).
    pub end: SourcePosition,
}

/// Validated Source Map v3 mapping for externally transformed JavaScript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalSourceMap {
    files: Vec<ExternalSourceFile>,
    lines: Vec<Vec<MappingSegment>>,
}

impl ExternalSourceMap {
    /// Parses and validates a standard, non-indexed Source Map v3 document.
    ///
    /// Source paths are normalized relative to the generated file's directory.
    /// Absolute filesystem paths, unsupported URL schemes, workspace traversal,
    /// duplicate generated columns and malformed VLQ data are rejected.
    /// sourcesContent is optional; without it the source digest is unknown.
    pub fn parse(generated: &SourceFile, json: &str) -> Result<Self, SourceMapError> {
        if json.len() > MAX_MAP_BYTES {
            return Err(SourceMapError::new("source map exceeds the 16 MiB limit"));
        }
        let value: Value = serde_json::from_str(json).map_err(|error| {
            SourceMapError::new(format!("source map is not valid JSON: {error}"))
        })?;
        let object = value
            .as_object()
            .ok_or_else(|| SourceMapError::new("source map must be a JSON object"))?;
        if object.get("version").and_then(Value::as_u64) != Some(3) {
            return Err(SourceMapError::new(
                "only Source Map version 3 is supported",
            ));
        }
        if object.contains_key("sections") {
            return Err(SourceMapError::new(
                "indexed source maps with sections are not supported; flatten the map before ingestion",
            ));
        }

        let sources = object
            .get("sources")
            .and_then(Value::as_array)
            .ok_or_else(|| SourceMapError::new("source map sources must be an array"))?;
        if sources.is_empty() || sources.len() > MAX_SOURCES {
            return Err(SourceMapError::new(
                "source map source count is outside 1..=4096",
            ));
        }
        let source_root = match object.get("sourceRoot") {
            Some(Value::String(value)) => value.as_str(),
            None => "",
            _ => {
                return Err(SourceMapError::new(
                    "sourceRoot must be a string when present",
                ));
            }
        };
        if source_root.len() > MAX_PATH_BYTES {
            return Err(SourceMapError::new("sourceRoot exceeds the path limit"));
        }

        let source_contents = match object.get("sourcesContent") {
            Some(Value::Array(items))
                if items.len() == sources.len()
                    && items.iter().all(|item| item.is_string() || item.is_null()) =>
            {
                Some(items)
            }
            Some(Value::Array(_)) => {
                return Err(SourceMapError::new(
                    "sourcesContent must match sources and contain only strings or null",
                ));
            }
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err(SourceMapError::new(
                    "sourcesContent must be an array of strings/null or be omitted",
                ));
            }
        };
        let names = match object.get("names") {
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => items.len(),
            Some(Value::Array(_)) => {
                return Err(SourceMapError::new(
                    "source map names must contain only strings",
                ));
            }
            Some(Value::Null) | None => 0,
            Some(_) => return Err(SourceMapError::new("source map names must be an array")),
        };
        let mappings = object
            .get("mappings")
            .and_then(Value::as_str)
            .ok_or_else(|| SourceMapError::new("source map mappings must be a string"))?;
        if mappings.len() > MAX_MAP_BYTES {
            return Err(SourceMapError::new(
                "source map mappings exceed the size limit",
            ));
        }

        let generated_path = generated_path(generated.uri())?;
        let generated_directory = generated_path
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory);

        let mut files: Vec<ExternalSourceFile> = Vec::with_capacity(sources.len());
        let mut source_file_indices = Vec::with_capacity(sources.len());
        let mut source_content_line_lengths = Vec::with_capacity(sources.len());
        for (index, value) in sources.iter().enumerate() {
            let source = value
                .as_str()
                .ok_or_else(|| SourceMapError::new(format!("sources[{index}] must be a string")))?;
            let path = normalize_source_path(generated_directory, source_root, source)?;
            let language = language_for_path(&path);
            let source_content = source_contents.and_then(|items| items[index].as_str());
            source_content_line_lengths.push(
                source_content
                    .map(source_line_utf16_lengths)
                    .transpose()?,
            );
            let sha256 = source_content.map(|text| sha256_hex(text.as_bytes()));
            let path_digest = sha256_hex(path.as_bytes());
            let file = ExternalSourceFile {
                id: format!("source_{}", &path_digest[..32]),
                path,
                language,
                sha256,
            };

            if let Some(existing_index) = files.iter().position(|item| item.id == file.id) {
                let previous = &files[existing_index];
                if previous.path != file.path || previous.sha256 != file.sha256 {
                    return Err(SourceMapError::new(
                        "the source map assigns conflicting contents to one normalized source path",
                    ));
                }
                source_file_indices.push(existing_index);
            } else {
                source_file_indices.push(files.len());
                files.push(file);
            }
        }

        let mut lines = Vec::new();
        let mut source_index = 0_i64;
        let mut original_line = 0_i64;
        let mut original_column = 0_i64;
        let mut name_index = 0_i64;
        for (line_number, encoded_line) in mappings.split(';').enumerate() {
            if line_number >= MAX_MAPPED_LINES {
                return Err(SourceMapError::new(
                    "source map has too many generated lines",
                ));
            }
            let mut generated_column = 0_i64;
            let mut previous_column = None;
            let mut segments = Vec::new();
            if !encoded_line.is_empty() {
                for (segment_number, encoded_segment) in encoded_line.split(',').enumerate() {
                    if encoded_segment.is_empty() {
                        return Err(SourceMapError::new(format!(
                            "empty mapping segment at generated line {} segment {}",
                            line_number + 1,
                            segment_number + 1
                        )));
                    }
                    let fields = decode_vlq(encoded_segment)?;
                    if !matches!(fields.len(), 1 | 4 | 5) {
                        return Err(SourceMapError::new(format!(
                            "mapping segment at generated line {} has {} fields; expected 1, 4 or 5",
                            line_number + 1,
                            fields.len()
                        )));
                    }
                    generated_column = generated_column
                        .checked_add(fields[0])
                        .ok_or_else(|| SourceMapError::new("generated column delta overflow"))?;
                    if generated_column < 0 || generated_column > u32::MAX as i64 {
                        return Err(SourceMapError::new(
                            "generated column is outside the supported range",
                        ));
                    }
                    if previous_column.is_some_and(|previous| generated_column <= previous) {
                        return Err(SourceMapError::new(
                            "source map contains overlapping or non-monotonic generated columns",
                        ));
                    }
                    previous_column = Some(generated_column);

                    if fields.len() == 1 {
                        segments.push(MappingSegment {
                            generated_column: generated_column as u32,
                            source_index: None,
                            original_line: 0,
                            original_column: 0,
                        });
                        continue;
                    }

                    source_index = source_index
                        .checked_add(fields[1])
                        .ok_or_else(|| SourceMapError::new("source index delta overflow"))?;
                    original_line = original_line
                        .checked_add(fields[2])
                        .ok_or_else(|| SourceMapError::new("original line delta overflow"))?;
                    original_column = original_column
                        .checked_add(fields[3])
                        .ok_or_else(|| SourceMapError::new("original column delta overflow"))?;
                    if source_index < 0
                        || source_index as usize >= source_file_indices.len()
                        || original_line < 0
                        || original_line >= u32::MAX as i64
                        || original_column < 0
                        || original_column > u32::MAX as i64
                    {
                        return Err(SourceMapError::new(
                            "source map contains an out-of-range original location",
                        ));
                    }
                    if let Some(line_lengths) = source_content_line_lengths
                        .get(source_index as usize)
                        .and_then(Option::as_ref)
                    {
                        let Some(max_column) = line_lengths.get(original_line as usize) else {
                            return Err(SourceMapError::new(
                                "source map original line is outside sourcesContent",
                            ));
                        };
                        if original_column as u32 > *max_column {
                            return Err(SourceMapError::new(
                                "source map original column is outside sourcesContent",
                            ));
                        }
                    }
                    if fields.len() == 5 {
                        name_index = name_index
                            .checked_add(fields[4])
                            .ok_or_else(|| SourceMapError::new("name index delta overflow"))?;
                        if name_index < 0 || name_index as usize >= names {
                            return Err(SourceMapError::new(
                                "source map contains an out-of-range name index",
                            ));
                        }
                    }

                    segments.push(MappingSegment {
                        generated_column: generated_column as u32,
                        source_index: Some(source_file_indices[source_index as usize]),
                        original_line: original_line as u32,
                        original_column: original_column as u32,
                    });
                }
            }
            lines.push(segments);
        }

        Ok(Self { files, lines })
    }

    /// Returns all original source files in deterministic map order.
    pub fn files(&self) -> &[ExternalSourceFile] {
        &self.files
    }

    /// Maps a generated position using the Source Map v3 greatest-lower-bound
    /// segment rule. An explicit one-field unmapped segment masks earlier
    /// mappings on the same generated line.
    pub fn map_position(&self, line: u32, column: u32) -> Option<(usize, SourcePosition)> {
        let segments = self.lines.get(line.checked_sub(1)? as usize)?;
        let segment = segments
            .iter()
            .rev()
            .find(|segment| segment.generated_column <= column)?;
        let source_index = segment.source_index?;
        Some((
            source_index,
            SourcePosition {
                line: segment.original_line.checked_add(1)?,
                column_utf16: segment.original_column,
            },
        ))
    }

    /// Maps both endpoints of a half-open generated span. Each endpoint uses
    /// the standard greatest-lower-bound lookup. Spans crossing source files,
    /// unmapped endpoints or reversed original ranges are not guessed.
    pub fn map_span(&self, span: SourceSpan) -> Option<MappedSourceSpan> {
        let (start_index, start) = self.map_position(span.start.line, span.start.column_utf16)?;
        let (end_index, end) = if span.is_empty() {
            (start_index, start)
        } else {
            self.map_position(span.end.line, span.end.column_utf16)?
        };
        if start_index != end_index
            || !position_after(&start, &end)
            || (!span.is_empty() && start == end)
        {
            return None;
        }
        if span.is_empty() {
            return Some(MappedSourceSpan {
                source: self.files.get(start_index)?.reference(),
                start,
                end,
            });
        }

        // Source maps are sparse point mappings. Checking only the two
        // endpoints can incorrectly accept a span that crosses an unmapped
        // segment or another source and later returns to the first file.
        // Verify every mapping boundary covered by the half-open interval.
        let first_line = span.start.line;
        let last_line = span.end.line;
        let mut previous_original = start;
        for line in first_line..=last_line {
            let segments = self.lines.get(line.checked_sub(1)? as usize)?;
            let lower_column = if line == first_line {
                span.start.column_utf16
            } else {
                0
            };
            let upper_column = if line == last_line {
                span.end.column_utf16
            } else {
                u32::MAX
            };
            let active = segments
                .iter()
                .rev()
                .find(|segment| segment.generated_column <= lower_column)?;
            if active.source_index != Some(start_index) {
                return None;
            }
            if line > first_line {
                if active.generated_column != 0 {
                    // The source map does not cover the beginning of this
                    // generated line, so the crossing portion is not resolvable.
                    return None;
                }
                let original = SourcePosition {
                    line: active.original_line.checked_add(1)?,
                    column_utf16: active.original_column,
                };
                if !position_after(&previous_original, &original) {
                    return None;
                }
                previous_original = original;
            }

            for segment in segments.iter().filter(|segment| {
                segment.generated_column > lower_column && segment.generated_column <= upper_column
            }) {
                if segment.source_index != Some(start_index) {
                    return None;
                }
                let original = SourcePosition {
                    line: segment.original_line.checked_add(1)?,
                    column_utf16: segment.original_column,
                };
                if !position_after(&previous_original, &original) {
                    return None;
                }
                previous_original = original;
            }
        }

        Some(MappedSourceSpan {
            source: self.files.get(start_index)?.reference(),
            start,
            end,
        })
    }
}

fn position_after(start: &SourcePosition, end: &SourcePosition) -> bool {
    (end.line, end.column_utf16) >= (start.line, start.column_utf16)
}

/// Returns UTF-16 code-unit lengths for each source line, matching SourceFile's
/// line terminators and preserving the trailing empty line after a final newline.
fn source_line_utf16_lengths(text: &str) -> Result<Vec<u32>, SourceMapError> {
    let mut lengths = vec![0_u32];
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                if characters.peek() == Some(&'\n') {
                    characters.next();
                }
                if lengths.len() >= MAX_MAPPED_LINES {
                    return Err(SourceMapError::new(
                        "sourcesContent has too many lines to validate safely",
                    ));
                }
                lengths.push(0);
            }
            '\n' | '\u{2028}' | '\u{2029}' => {
                if lengths.len() >= MAX_MAPPED_LINES {
                    return Err(SourceMapError::new(
                        "sourcesContent has too many lines to validate safely",
                    ));
                }
                lengths.push(0);
            }
            value => {
                let current = lengths
                    .last_mut()
                    .expect("source content line table always has one line");
                *current = current
                    .checked_add(value.len_utf16() as u32)
                    .ok_or_else(|| {
                        SourceMapError::new("sourcesContent line length exceeds the supported range")
                    })?;
            }
        }
    }
    Ok(lengths)
}

fn decode_vlq(encoded: &str) -> Result<Vec<i64>, SourceMapError> {
    let mut output = Vec::new();
    let mut value = 0_u128;
    let mut shift = 0_u32;
    for byte in encoded.bytes() {
        let digit = decode_base64(byte)
            .ok_or_else(|| SourceMapError::new("source map contains a non-base64 VLQ character"))?;
        let payload = u128::from(digit & 31);
        value |= payload
            .checked_shl(shift)
            .ok_or_else(|| SourceMapError::new("source map VLQ shift overflows"))?;
        if digit & 32 != 0 {
            shift += 5;
            if shift > 65 {
                return Err(SourceMapError::new("source map VLQ value is too large"));
            }
            continue;
        }

        let magnitude = value >> 1;
        if magnitude > i64::MAX as u128 {
            return Err(SourceMapError::new(
                "source map VLQ value is outside the signed range",
            ));
        }
        let signed = if value & 1 == 1 {
            -(magnitude as i64)
        } else {
            magnitude as i64
        };
        output.push(signed);
        value = 0;
        shift = 0;
    }
    if shift != 0 {
        return Err(SourceMapError::new("source map VLQ segment ends mid-value"));
    }
    Ok(output)
}

fn decode_base64(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn generated_path(uri: &str) -> Result<String, SourceMapError> {
    let path = if let Some(path) = uri.strip_prefix("memory://") {
        path.trim_start_matches('/')
    } else if let Some(path) = uri.strip_prefix("webpack:///") {
        path
    } else {
        uri
    };
    normalize_path("", path)
}

fn normalize_source_path(
    generated_directory: &str,
    source_root: &str,
    source: &str,
) -> Result<String, SourceMapError> {
    let source = strip_virtual_scheme(source)?;
    let root = if source_root.is_empty() {
        String::new()
    } else {
        strip_virtual_scheme(source_root)?
    };
    let rooted = if root.is_empty() {
        source
    } else if root.ends_with('/') {
        format!("{root}{source}")
    } else {
        format!("{root}/{source}")
    };
    if rooted.starts_with('/') {
        return Err(SourceMapError::new(
            "absolute source map paths are not accepted; use workspace-relative source paths",
        ));
    }
    normalize_path(generated_directory, &rooted)
}

fn strip_virtual_scheme(value: &str) -> Result<String, SourceMapError> {
    if let Some(path) = value.strip_prefix("webpack:///") {
        return Ok(path.to_owned());
    }
    if let Some(path) = value.strip_prefix("webpack://") {
        // Webpack commonly emits webpack://<namespace>/./src/file.ts.
        return Ok(path.split_once('/').map_or("", |(_, path)| path).to_owned());
    }
    if value.contains("://") || value.starts_with("file:") {
        return Err(SourceMapError::new(
            "source map paths must be workspace-relative; external URL and file schemes are rejected",
        ));
    }
    Ok(value.to_owned())
}

fn normalize_path(base: &str, value: &str) -> Result<String, SourceMapError> {
    if value.len() > MAX_PATH_BYTES
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains(':')
        || value.as_bytes().contains(&0)
    {
        return Err(SourceMapError::new(
            "source map path is invalid or exceeds the path limit",
        ));
    }
    let mut parts = Vec::<&str>::new();
    for part in base.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if parts.pop().is_none() {
                return Err(SourceMapError::new(
                    "source map path traverses above the workspace root",
                ));
            }
        } else {
            parts.push(part);
        }
    }
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(SourceMapError::new(
                        "source map path traverses above the workspace root",
                    ));
                }
            }
            value => parts.push(value),
        }
    }
    if parts.is_empty() {
        return Err(SourceMapError::new(
            "source map path resolves to an empty path",
        ));
    }
    let path = parts.join("/");
    if path.len() > MAX_PATH_BYTES {
        return Err(SourceMapError::new(
            "normalized source map path exceeds the path limit",
        ));
    }
    Ok(path)
}

fn language_for_path(path: &str) -> SourceLanguage {
    if path.ends_with(".ts")
        || path.ends_with(".tsx")
        || path.ends_with(".mts")
        || path.ends_with(".cts")
    {
        SourceLanguage::Typescript
    } else if path.ends_with(".json") {
        SourceLanguage::Json
    } else if path.ends_with(".js") || path.ends_with(".mjs") || path.ends_with(".cjs") {
        SourceLanguage::Javascript
    } else {
        SourceLanguage::Synthetic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generated() -> SourceFile {
        SourceFile::new(
            "bundle",
            "memory:///dist/bundle.js",
            None,
            "const value = 1;\n",
        )
        .expect("generated source")
    }

    fn map(mappings: &str, original: &str) -> String {
        format!(
            r#"{{"version":3,"sources":["../src/main.ts"],"names":[],"mappings":"{mappings}","sourcesContent":[{original:?}]}}"#
        )
    }

    #[test]
    fn maps_generated_positions_to_stable_original_typescript_identity() {
        let map = ExternalSourceMap::parse(&generated(), &map("AAAA", "const value: number = 1;"))
            .expect("valid v3 map");
        let mapped = map
            .map_position(1, 12)
            .expect("greatest-lower-bound mapping exists");
        assert_eq!(mapped.0, 0);
        assert_eq!(mapped.1.line, 1);
        assert_eq!(mapped.1.column_utf16, 0);
        assert_eq!(map.files()[0].path, "src/main.ts");
        assert_eq!(map.files()[0].language, SourceLanguage::Typescript);
        assert!(map.files()[0].id.starts_with("source_"));
        assert!(map.files()[0].sha256.is_some());
    }

    #[test]
    fn source_identity_is_path_stable_while_digest_tracks_content_revisions() {
        let first =
            ExternalSourceMap::parse(&generated(), &map("AAAA", "const value: number = 1;"))
                .expect("first map");
        let second =
            ExternalSourceMap::parse(&generated(), &map("AAAA", "const value: number = 2;"))
                .expect("second map");
        assert_eq!(first.files()[0].id, second.files()[0].id);
        assert_ne!(first.files()[0].sha256, second.files()[0].sha256);
    }

    #[test]
    fn validates_original_mapping_positions_against_sources_content() {
        let missing_line =
            ExternalSourceMap::parse(&generated(), &map("AACA", "one"));
        assert!(
            missing_line
                .unwrap_err()
                .to_string()
                .contains("original line is outside sourcesContent")
        );

        let oversized_column =
            ExternalSourceMap::parse(&generated(), &map("AAAU", "one"));
        assert!(
            oversized_column
                .unwrap_err()
                .to_string()
                .contains("original column is outside sourcesContent")
        );
    }

    #[test]
    fn validates_source_map_columns_in_utf16_code_units() {
        let valid = ExternalSourceMap::parse(&generated(), &map("AAAI", "a😀b"))
            .expect("column 4 is the end of a😀b in UTF-16 code units");
        assert_eq!(
            valid.map_position(1, 0).expect("mapping").1.column_utf16,
            4
        );

        let invalid = ExternalSourceMap::parse(&generated(), &map("AAAJ", "a😀b"));
        assert!(
            invalid
                .unwrap_err()
                .to_string()
                .contains("original column is outside sourcesContent")
        );
    }

    #[test]
    fn explicit_unmapped_segment_masks_prior_mapping() {
        let map = ExternalSourceMap::parse(&generated(), &map("AAAA,C", "source"))
            .expect("valid map with an unmapped segment");
        assert!(map.map_position(1, 0).is_some());
        assert!(map.map_position(1, 1).is_none());
    }

    #[test]
    fn rejects_duplicate_generated_columns_and_malformed_vlq() {
        let duplicate = ExternalSourceMap::parse(&generated(), &map("AAAA,AAAA", "source"));
        assert!(duplicate.unwrap_err().to_string().contains("overlapping"));
        let malformed = ExternalSourceMap::parse(&generated(), &map("g", "source"));
        assert!(malformed.is_err());
    }

    #[test]
    fn rejects_paths_that_escape_the_workspace_and_indexed_maps() {
        let traversal = ExternalSourceMap::parse(
            &generated(),
            r#"{"version":3,"sources":["../../../secret.ts"],"names":[],"mappings":"AAAA"}"#,
        );
        assert!(
            traversal
                .unwrap_err()
                .to_string()
                .contains("above the workspace root")
        );
        let indexed = ExternalSourceMap::parse(&generated(), r#"{"version":3,"sections":[]}"#);
        assert!(indexed.unwrap_err().to_string().contains("indexed"));
    }

    #[test]
    fn rejects_source_content_shape_mismatches_and_unknown_name_indices() {
        let bad_content = r#"{"version":3,"sources":["../src/main.ts"],"sourcesContent":[4],"names":[],"mappings":"AAAA"}"#;
        assert!(ExternalSourceMap::parse(&generated(), bad_content).is_err());
        let bad_name =
            r#"{"version":3,"sources":["../src/main.ts"],"names":[],"mappings":"AAAAA"}"#;
        assert!(ExternalSourceMap::parse(&generated(), bad_name).is_err());
    }

    #[test]
    fn maps_spans_only_when_both_endpoints_resolve_to_one_source() {
        let map =
            ExternalSourceMap::parse(&generated(), &map("AAAA,EAAE", "source")).expect("valid map");
        let mapped = map
            .map_span(SourceSpan {
                start_byte: 2,
                end_byte: 4,
                start: SourcePosition {
                    line: 1,
                    column_utf16: 0,
                },
                end: SourcePosition {
                    line: 1,
                    column_utf16: 2,
                },
            })
            .expect("both endpoints resolve to one source file");
        assert_eq!(mapped.source.path, "src/main.ts");
        assert_eq!(
            mapped.start,
            SourcePosition {
                line: 1,
                column_utf16: 0
            }
        );
        assert_eq!(
            mapped.end,
            SourcePosition {
                line: 1,
                column_utf16: 2
            }
        );
    }

    #[test]
    fn refuses_to_invent_a_non_empty_span_from_a_single_mapping_anchor() {
        let map =
            ExternalSourceMap::parse(&generated(), &map("AAAA", "source")).expect("valid map");
        let span = SourceSpan {
            start_byte: 0,
            end_byte: 2,
            start: SourcePosition {
                line: 1,
                column_utf16: 0,
            },
            end: SourcePosition {
                line: 1,
                column_utf16: 2,
            },
        };
        assert!(map.map_span(span).is_none());
    }

    #[test]
    fn refuses_spans_that_cross_original_source_files() {
        let generated = generated();
        let json = r#"{"version":3,"sources":["../src/first.ts","../src/second.ts"],"names":[],"mappings":"AAAA,ECAA"}"#;
        let map = ExternalSourceMap::parse(&generated, json)
            .expect("valid map with two original sources");
        let span = SourceSpan {
            start_byte: 0,
            end_byte: 2,
            start: SourcePosition {
                line: 1,
                column_utf16: 0,
            },
            end: SourcePosition {
                line: 1,
                column_utf16: 2,
            },
        };
        assert!(map.map_span(span).is_none());
    }

    #[test]
    fn refuses_spans_with_an_unmapped_internal_segment_even_when_endpoints_map() {
        let map = ExternalSourceMap::parse(&generated(), &map("AAAA,C,CAAC", "source"))
            .expect("valid map with an unmapped middle segment");
        let span = SourceSpan {
            start_byte: 0,
            end_byte: 2,
            start: SourcePosition {
                line: 1,
                column_utf16: 0,
            },
            end: SourcePosition {
                line: 1,
                column_utf16: 2,
            },
        };
        assert!(map.map_span(span).is_none());
    }

    #[test]
    fn refuses_spans_that_switch_sources_and_switch_back() {
        let json = r#"{"version":3,"sources":["../src/first.ts","../src/second.ts"],"names":[],"mappings":"AAAA,CCAC,CDAC"}"#;
        let map = ExternalSourceMap::parse(&generated(), json)
            .expect("valid map that switches sources internally");
        let span = SourceSpan {
            start_byte: 0,
            end_byte: 2,
            start: SourcePosition {
                line: 1,
                column_utf16: 0,
            },
            end: SourcePosition {
                line: 1,
                column_utf16: 2,
            },
        };
        assert!(map.map_span(span).is_none());
    }

    #[test]
    fn rejects_non_string_source_root() {
        let invalid = r#"{"version":3,"sourceRoot":7,"sources":["main.ts"],"mappings":"AAAA"}"#;
        assert!(ExternalSourceMap::parse(&generated(), invalid).is_err());
    }
}
