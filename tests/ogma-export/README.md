# OGM-55 export macro compile fixtures

Run from the repository root:

```sh
python tests/ogma-export/run_ui.py
```

The harness creates isolated temporary Cargo consumers and checks supported
function/type declarations, configuration-gated exports, and negative compiler
fixtures. Expected
diagnostic fragments are asserted, so an unrelated Cargo failure cannot be
mistaken for a successful compile-fail case. Build output is isolated under
the ignored root `target/ogma-export-ui` directory.
