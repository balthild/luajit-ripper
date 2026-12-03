# Working in This Repository

Conventions for agents working in this repository. `luajit-ripper` is a LuaJIT 2.1 bytecode
decompiler written in Rust. **Project knowledge — design reasons, pitfalls, rejected approaches —
lives in [docs/internal/](docs/internal/); this file covers only how to work**: how to decide, how
to establish evidence, where knowledge lands. This file **does not restate** project knowledge —
duplication rots, and two copies are bound to diverge. Point, don't copy.

Core principles:

- **Better to fail or produce noise than emit semantically incorrect code.** A decompiler that emits
  incorrect Lua misleads far more than one that refuses to decompile.
- **Hard acceptance line**: Default mode over `_ignored/ljbc` must be completely clean (`19671
  successful, 0 partial, 0 failed`) with zero diff against the baseline directory; `cargo clippy
  --all-targets`, `cargo fmt --check`, and `cargo test` must all pass.

## 1. The User Decides

- **After measuring, show the user the data first; wait for confirmation before deciding.** Until
  the user confirms, do not announce a conclusion the moment the measurement finishes, do not write
  it into a document as "adopted / rejected", and never take an irreversible action on that basis —
  deleting an experiment branch, merging, changing product strategy.
- You may offer your own reading, suggestions, and recommendations, but mark them as suggestions;
  **the conclusion and the decision belong to the user**.
- Disagree out loud; do not obey in silence. But defer to the user's decision in the end.

## 2. Evidence

- Only facts readable from the code, real command output, and measured numbers count. **Label
  inferences as inferences.**
- **Before citing "this project's convention", grep this repository.** There is history here: rules
  from another repository — an upstream project, another language ecosystem — were once taken as
  this repository's conventions, and wrong conclusions followed.
- **Do not guess CFG shapes from text output alone.** Trace with targeted probes, verify at the
  bytecode level with `luajit -bl`, and check against the three-way baseline (`ljr` vs `ljd` vs
  `ljdv2`).

## 3. Where Knowledge Lands

- Project knowledge — design reasons, architecture, constraints, pitfalls, rejected approaches —
  goes into [docs/internal/](docs/internal/).
- Unfinished work → a dedicated plan document under `docs/internal/`; finished knowledge does not go
  there.
- Anything specific to **one machine or one person's environment** → not in the repository (local
  paths, personal preferences, and the like). But a **project-level decision reason** that a
  personal environment gave rise to is recorded.
- **When new evidence overturns a record, correct it in place; do not leave two contradictory
  conclusions.**
- **Structure over append**: when adding content to existing documentation, place it in the
  conceptually appropriate section rather than blindly appending to the end of the file. Blind
  appending places unrelated things next to each other and scatters related knowledge across the
  document.
- **After changing the architecture or engineering design, or after changing behaviour, re-read the
  relevant docs before committing**, and see whether anything in them has gone stale. If so, fix it
  **in the same commit as the code**. This is not "while you're at it": only the person who made the
  change knows which descriptions it invalidates, and a doc that disagrees with the code will
  mislead whoever comes next.
- **For anything not yet written down, first judge whether it is worth writing; write only what
  is.** The test is weight: system constraints, design reasons, pitfall records, rejected
  approaches, old conclusions that would make a newcomer judge wrongly → write it. **Cosmetic
  appearance or behaviour tweaks are not written; neither are ordinary bugs that no pitfall
  caused.**
- **When unsure, ask the user directly** (section 1). Do not decide on your own.

## 4. Experiments

When the user says "run an experiment", treat it as an experiment, not as a design change:

- **Before starting, confirm the working tree is clean** (`git status`), so that a failure can be
  rolled back cleanly; if it is not clean, say so before starting.
- **There is no time limit.** Elapsed time is not a criterion, and it **must never** be used to talk
  the user out of an experiment; do not argue against one on cost, or on the grounds that "the
  current approach is already reasonable".
- When the experiment is done, by default **delete the experiment branch** and write the conclusion
  into `docs/internal/` — but **confirm with the user first** (section 1).

## 5. Testing and Verification

- **Verification triple**: `cargo clippy --all-targets`, `cargo fmt --check`, `cargo test`.
- **The binary needs `--features cli`**: `cargo build --release` alone builds only the library and
  leaves `target/release/luajit-ripper` stale. Always build the binary with `--features cli`.
- **Beware stale artifacts from wrappers (e.g. kache)**: touch modified source files and bypass
  caching wrappers when rebuilds seem suspiciously fast (~0.01s) or prints do not appear. Run `cargo
  clean -p luajit-ripper` if two binaries built from the same lib disagree.
- **Scope sweeps after refactors**: `src/**` is not the only surface. `tests/**` and `examples/**`
  are separate crates that share the API. Sweep with `grep -rn '<pattern>' src tests examples`.
- **Corpus behavioral regression net**:
  - `_ignored/ljbc` (19671 dumps): release build decompile to directory, `diff -r` against baseline.
    Must be `19671 successful, 0 partial, 0 failed` with 0 diff. Full directory run takes ~7s.
  - `_ignored/ljbc-configs` (2084 dumps): exercises table and string reconstruction.
- **Write only tests that decide something clearly**: structural facts such as decompiler output,
  AST invariants, round-trip convergence, and exit codes.

## 6. Formatting

- **Run `make format` before every commit**; never leave an unformatted file in the repository.
  Unrelated changes that formatting drags in are fine to commit alongside; there is no need to split
  or revert them to keep the commit clean.
