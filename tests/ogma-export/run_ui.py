#!/usr/bin/env python3
"""Compile-pass/compile-fail checks for generated Rust export metadata and adapters."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EMBEDDING = ROOT / "crates" / "ogma-embedding"

def run_fixture(name: str, source: str, expected_error: str | None) -> None:
    with tempfile.TemporaryDirectory(prefix=f"ogma-export-{name}-") as temporary:
        package = Path(temporary)
        (package / "src").mkdir()
        (package / "Cargo.toml").write_text(
            "[package]\n"
            f'name = "ogma-export-ui-{name}"\n'
            'version = "0.0.0"\n'
            'edition = "2024"\n\n'
            "[workspace]\n\n"
            "[dependencies]\n"
            f'ogma-embedding = {{ path = "{EMBEDDING.as_posix()}" }}\n',
            encoding="utf-8",
        )
        (package / "src" / "lib.rs").write_text(source, encoding="utf-8")
        env = os.environ.copy()
        env["CARGO_TARGET_DIR"] = str(ROOT / "target" / "ogma-export-ui")
        env["CARGO_TERM_COLOR"] = "never"
        command = [
            "cargo",
            "check",
            "--manifest-path",
            str(package / "Cargo.toml"),
            "--message-format",
            "short",
        ]
        completed = subprocess.run(
            command,
            cwd=ROOT,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )
        if expected_error is None:
            if completed.returncode != 0:
                raise RuntimeError(f"compile-pass fixture {name} failed:\n{completed.stdout}")
            print(f"PASS {name}")
            return
        if completed.returncode == 0:
            raise RuntimeError(f"compile-fail fixture {name} unexpectedly compiled")
        if expected_error not in completed.stdout:
            raise RuntimeError(
                f"compile-fail fixture {name} did not report {expected_error!r}:\n{completed.stdout}"
            )
        print(f"PASS {name} (rejected with the expected diagnostic)")


def main() -> int:
    fixtures = [
        (
            "supported_exports",
            """
use ogma_embedding::{ogma_export, OgmaExport};

#[derive(OgmaExport)]
pub struct Vec2 { pub x: f64, pub y: f64 }

#[derive(OgmaExport)]
pub struct Metadata {
    pub optional: Option<i32>,
    pub completion: Result<(), String>,
    pub vector: Vec2,
}

#[ogma_export]
pub fn echo_vector(value: Vec2) -> Vec2 { value }

#[ogma_export]
pub fn echo_metadata(value: Metadata) -> Metadata { value }

#[ogma_export(required_capabilities = 2, effects = 4)]
pub fn add(left: f64, right: f64) -> f64 { left + right }

#[ogma_export]
pub fn finish() -> Result<(), String> { Ok(()) }

#[ogma_export]
impl Vec2 {
    pub fn length(&self) -> f64 { (self.x * self.x + self.y * self.y).sqrt() }
}
""",
            None,
        ),
        (
            "async_export_functions",
            """
use ogma_embedding::ogma_export;

#[ogma_export]
pub async fn async_value(value: i32) -> i32 { value + 1 }

#[ogma_export]
pub async fn async_fallible(value: String) -> Result<i32, String> {
    value.parse().map_err(|_| "not an integer".to_owned())
}
""",
            None,
        ),
        (
            "sync_export_cannot_declare_suspend",
            """
use ogma_embedding::ogma_export;

#[ogma_export(effects = 8)]
pub fn sync_value(value: i32) -> i32 { value }
""",
            "unsupported or suspending effects are not exportable in ABI v1",
        ),
        (
            "case_distinct_function_names",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn foo(value: f64) -> f64 { value }
#[ogma_export]
pub fn FOO(value: f64) -> f64 { value }
""",
            None,
        ),
        (
            "cfg_disabled_free_function",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
#[cfg(any())]
pub fn disabled() {}
const _: () = { let _ = __OGMA_EXPORT_disabled; };
""",
            "cannot find value",
        ),
        (
            "cfg_disabled_impl_method",
            """
use ogma_embedding::ogma_export;
pub struct Service;
#[ogma_export]
impl Service {
    pub fn enabled(&self) {}
    #[cfg(any())]
    pub fn disabled(&self) {}
}
const _: () = { let _ = Service::__OGMA_EXPORT_disabled; };
""",
            "no associated function or constant named",
        ),
        (
            "cfg_attr_disabled_free_function",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
#[cfg_attr(all(), cfg(any()))]
pub fn disabled() {}
const _: () = { let _ = __OGMA_EXPORT_disabled; };
""",
            "cannot find value",
        ),
        (
            "type_rejects_function_only_options",
            """
use ogma_embedding::OgmaExport;
#[derive(OgmaExport)]
#[ogma(required_capabilities = 1)]
pub struct Invalid { pub value: u32 }
""",
            "capabilities and effects are only valid for function exports",
        ),
        (
            "non_primitive_type_with_primitive_name",
            """
use ogma_embedding::ogma_export;
mod external {
    pub type f64 = i32;
}
#[ogma_export]
pub fn invalid(value: external::f64) -> external::f64 { value }
""",
            "unsupported Ogma export type",
        ),
        (
            "private_function",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
fn hidden(value: f64) -> f64 { value }
""",
            "exported free functions must be declared pub",
        ),
        (
            "generic_function",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn identity<T>(value: T) -> T { value }
""",
            "generic export functions and explicit lifetime parameters are not supported",
        ),
        (
            "explicit_lifetime",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn echo<'a>(value: &'a str) -> String { value.to_owned() }
""",
            "generic export functions and explicit lifetime parameters are not supported",
        ),
        (
            "unsupported_container",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn find(value: Vec<i32>) -> i32 { value.len() as i32 }
""",
            "generic and container types are not supported",
        ),
        (
            "option_unit",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn invalid(value: Option<()>) -> Option<()> { value }
""",
            "Option<()> cannot be represented",
        ),
        (
            "nested_option",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn invalid(value: Option<Option<i32>>) -> Option<Option<i32>> { value }
""",
            "nested Option cannot be represented",
        ),
        (
            "unsupported_borrowed_string_adapter",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn invalid(value: &str) -> i32 { value.len() as i32 }
""",
            "automatic Ogma adapters support",
        ),
        (
            "safe_64bit_integer_adapter",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub fn echo_signed(value: i64) -> i64 { value }
#[ogma_export]
pub fn echo_unsigned(value: u64) -> u64 { value }
""",
            None,
        ),
        (
            "unexported_record_type",
            """
use ogma_embedding::ogma_export;
pub struct NotExported { pub value: i32 }
#[ogma_export]
pub fn invalid(value: NotExported) -> i32 { value.value }
""",
            "FromOgmaValue",
        ),
        (
            "reserved_enum_discriminator_field",
            """
use ogma_embedding::OgmaExport;
#[derive(OgmaExport)]
pub enum Invalid {
    Variant { __ogma_variant: String },
}
""",
            "__ogma_variant is reserved for the Ogma enum discriminator",
        ),
        (
            "private_struct_field",
            """
use ogma_embedding::OgmaExport;
#[derive(OgmaExport)]
pub struct Secret { pub visible: u32, hidden: u32 }
""",
            "all fields of an exported struct must be pub",
        ),
        (
            "generic_type",
            """
use ogma_embedding::OgmaExport;
#[derive(OgmaExport)]
pub struct Boxed<T> { pub value: T }
""",
            "generic exported types are not supported",
        ),
        (
            "unsafe_function",
            """
use ogma_embedding::ogma_export;
#[ogma_export]
pub unsafe fn raw(value: u64) -> u64 { value }
""",
            "unsafe Rust functions cannot be exported",
        ),
    ]

    for name, source, expected_error in fixtures:
        run_fixture(name, source, expected_error)

    print(f"Rust export metadata/adapter compile fixture suite passed ({len(fixtures)} fixtures).")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError) as error:
        print(f"Rust export macro fixture failure: {error}", file=sys.stderr)
        raise SystemExit(1)
