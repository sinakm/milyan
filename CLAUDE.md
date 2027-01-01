# milyan

Agent harness in Rust. `README.md` says how to use it. `docs/index.html` says how it was designed and built, step by step.

## Keep the build guide current

`docs/index.html` is edited by hand and is the only copy. When a change adds a feature or changes how one works, update it in the same commit:

1. Add a section for the new step at the end of `<main>`, with `id="step-N"`, and link it in the `<nav>` list. Cover what was added, how it works, how it was checked with real results, and its limits.
2. Update "Where it stands": the date, the number of steps, and the "Still open" list.
3. Leave older steps as written. They record what was true then. Correct one only when it was wrong at the time.
4. Add the step to "Build steps" in `README.md`.

Small fixes, refactors and dependency updates need no step.

This repository is public. Keep employer and client names, internal systems, personal paths, account names and credentials out of the guide and the code.

## Checks

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```
