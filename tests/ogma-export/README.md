# Rust export metadata and adapter compile fixtures

Run from the repository root:

```sh
python tests/ogma-export/run_ui.py
```

The harness creates isolated temporary Cargo consumers and checks compile-pass
fixtures for metadata and generated callable adapters across the supported primitive,
String, Option and Result profile. Compile-fail cases cover unsupported signatures,
generic containers, Option<()> (whose Some(()) and None states cannot be represented
distinctly), borrowed String adapters and integers that require BigInt.
Expected diagnostic fragments are asserted, so unrelated Cargo failures cannot
pass negative cases. Build output is isolated under the ignored root
`target/ogma-export-ui` directory.
