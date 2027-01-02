# milyan

Agent harness in Rust. `README.md` says how to use it. `docs/guide.html` says how it was designed and built, step by step.

## Keep the build guide current

`docs/guide.html` is edited by hand and is the only copy. When a change adds a feature or changes how one works, update it in the same commit:

1. Add a section for the new step at the end of `<main>`, with `id="step-N"`, and link it in the `<nav>` list. Cover what was added, how it works, how it was checked with real results, and its limits.
2. Update "Where it stands": the date, the number of steps, and the "Still open" list.
3. Leave older steps as written. They record what was true then. Correct one only when it was wrong at the time.
4. Add the step to "Build steps" in `README.md`.

Small fixes, refactors and dependency updates need no step.

## Website

GitHub Pages serves `docs/` from `main` at https://sinakm.github.io/milyan/. A push to `main` publishes it. `index.html` is the landing page, `benchmarks.html` holds the measurements, `guide.html` is the build guide.

The pages are plain HTML, CSS and JavaScript with no build step. `style.css` is shared. `site.js` draws each chart from the table inside its `<figure data-chart="...">`, so change a number in the table only. The header and footer are repeated in all three pages, so change them together. Load nothing from other sites; the font is in `docs/fonts/`.

The look is light only: white, black and red, with orange and yellow in the picture of the name. `name.js` draws that picture on the landing page: flat letters, no depth or shadow, with a band of dithered light. `logo.svg` is the small name with red squares, and `icon.svg` is the four squares in black, red, orange and yellow. `name.png` (README) and `social.png` (link previews) are still frames of the same picture: make them again when `name.js` changes.

When a benchmark is run for publication:

1. Run `scripts/bench_page.py add <output dir> --name <id> --title <text> --commit <rev>`. It copies the raw results to `docs/benchmarks/<id>/` and writes the table with its conditions. Never edit between the two `runs` markers in `benchmarks.html`; CI compares them with the raw results.
2. Read the raw results for private details before the commit. The script stops at what looks private, but it does not know everything.
3. Say in a `--note` how the tasks were chosen and anything else unusual. Publish every finished run of a set, not the best one.
4. Update the introduction of `benchmarks.html`, and the short tables in `README.md` and `index.html` when a headline number changes.

This repository is public. Keep employer and client names, internal systems, personal paths, account names and credentials out of the guide and the code.

## Checks

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 -m unittest discover scripts
python3 scripts/bench_page.py check
```
