Programs the VM-against-Lean run (`ci/check_core_differential.py`) found to differ, after
minimizing and fixing. Each `NAME.core` is a bare `(core 0.13 (Program ...))` with a zero-argument
entry, run against the generator's empty world (`gen_core.WORLD`). Every run of the script compares
these first, so a fix stays fixed. `entry-returns-one.core` is a seed fixture that keeps the path
exercised.

`lean-outcomes.json` records the canonical Lean `mocore` outcomes for lowerable generator seeds
0–255 and the generator's regression seeds. Each row holds a seed and a `[kind, detail]` result.
The Cargo test compares the Rust VM against these recorded outcomes. The differential script's
default mode continues to evaluate new seeds against Lean directly.
