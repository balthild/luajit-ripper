# Test Corpus and Verification

The decompiler enforces strict regression testing against real-world bytecode corpora.

## Verification Triple

Every commit must satisfy:

```sh
cargo clippy --all-targets
cargo fmt --check
cargo test
```

When building the binary, always enable `--features cli`:

```sh
RUSTC_WORKSPACE_WRAPPER="" RUSTC_WRAPPER="" cargo build --release --features cli
```

## Datasets

Two uncommitted local datasets reside in `_ignored/` (originating from production game logic):

1. **`_ignored/ljbc`**
   - 19671 bytecode dumps.
   - Hard acceptance line: `19671 successful, 0 partial, 0 failed` with zero diff against the
     baseline release directory.
   - Full directory decompile takes ~7s using multi-threaded execution.

2. **`_ignored/ljbc-configs`**
   - 2084 bytecode dumps of configuration tables.
   - Stresses string encoding, table constructor folding, and UTF-8 handling.

## Verification Workflow

1. **Full corpus regression test**:
   ```sh
   ./target/release/luajit-ripper --input _ignored/ljbc --output /tmp/decompiled_out
   diff -rq /tmp/baseline /tmp/decompiled_out
   ```
2. **Lua syntax validation**: Verifies that emitted source code parses cleanly under standard
   LuaJIT:
   ```sh
   find /tmp/decompiled_out -name '*.lua' | sort > /tmp/all_lua.txt
   luajit -e 'for l in io.lines("/tmp/all_lua.txt") do local f, e = loadfile(l); if not f then print(l, e) end end'
   ```
3. **Disassembly & Bytecode Comparison**: When comparing behavior with baseline decompilers (`ljd`
   and `luajit-decompiler-v2`), recompile the output with `luajit -b -g <file.lua> <file.ljbc>` and
   inspect bytecode side-by-side using `luajit -bl`.
