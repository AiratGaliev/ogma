# Rust export macro compile fixtures

Run from the repository root:

```sh
python tests/ogma-export/run_ui.py
```

The harness creates isolated temporary Cargo consumers and checks compile-pass
fixtures for scalar, Option and Result descriptors, plus compile-fail diagnostics
for unsupported signatures, generic containers and Option<()> (whose Some(()) and
None states cannot be represented distinctly in the current TypeScript profile).
Expected diagnostic fragments are asserted, so unrelated Cargo failures cannot
pass negative cases. Build output is isolated under the ignored root
`target/ogma-export-ui` directory.
