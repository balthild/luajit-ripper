# Pitfalls and Rejected Approaches

Documented design failures, invalid assumptions, and dead ends encountered during decompiler
development.

## Rejected Approaches

1. **CFG shape-based branch collapsing (`collapse_meeting_branches`, `follow_arm`)**
   - _Hypothesis_: Reconstructing meeting `if` branches by inspecting CFG reachability and finding
     common successor targets.
   - _Outcome_: Caused hundreds to thousands of regressions across the 19671 dump test corpus (e.g.
     unconditionally emitting `return false` or bypassing conditional guards in `001bea`, `026fba`,
     `003f77a2`).
   - _Root cause_: In an AST that lacks explicit high-level evidence, a normal `if not X then BODY
     end` has a CFG topology isomorphic to an empty-branch condition and short-circuited `and`
     evaluations. Pure topological matching cannot reliably distinguish them.

2. **Reachability-based block pruning via `warpins_count == 0`**
   - _Hypothesis_: Blocks with zero in-edges are unreferenced dead code and can be discarded.
   - _Outcome_: Matched 1704 blocks across the test corpus, silently breaking valid structures.
   - _Root cause_: AST transformations run iteratively. A block with `warpins_count == 0` is often
     an uncollapsed branch of a ternary or short-circuit expression awaiting folding by
     `slotworks::simplify_ast`. Graph reachability does not equal source expressibility.

3. **In-place block removal during `visit_blocks` traversal**
   - _Hypothesis_: Mutating the `blocks` slice during iteration to prune discarded nodes.
   - _Outcome_: `visit_blocks` simultaneously maintains an in-progress `fixed` accumulator and an
     active iteration index. Removing elements from `blocks` caused index desynchronization and
     emitted duplicated blocks.

4. **Arbitrary scope/variable reconstruction without ground-truth evidence (T7)**
   - _Hypothesis_: Reconstructing original local variable names and scopes for stripped binaries
     using heuristics.
   - _Outcome_: Decided strictly against. In stripped bytecode dumps, variable names and scope
     boundaries are permanently lost. Heuristically fusing registers creates silent semantic bugs by
     aliasing variables across scopes. Unnamed registers must reliably retain raw `slotN`
     placeholders rather than guessing.

5. **Goto statement reconstruction (`--gotos`, T8)**
   - _Hypothesis_: Emitting Lua `goto` labels to resolve unstructured irreducible CFGs.
   - _Outcome_: Net negative. Lua grammar places strict constraints on labels: labels cannot follow
     a terminal `return` inside the same block, nor can `goto` jump across local variable
     definitions. Transforming unstructured CFGs into `goto` chains created unparseable syntax
     errors across test fixtures.

6. **Unconditional `local_end = u32::MAX` on captured registers**
   - _Hypothesis_: Extending upvalue lifetimes across the entire parent prototype to simplify
     closure linking.
   - _Outcome_: Fused reused registers across unrelated variables into a single name, turning
     modular class/table setups into multiple reassignments of a single variable.

## Known Pitfalls

- **`warp_target()` on `ConditionalWarp` returns `false_target`**: Calling `warp_target()` or
  `warp_target_or_end()` on a `ConditionalWarp` returns `false_target` (the jumping branch target),
  not the fallthrough `true_target`. Always use `false_target()` or `conditional_targets()` when
  reading a conditional branch specifically.
- **`Block.meta.addr` must remain 0**: Giving blocks non-zero metadata addresses causes
  `locals::process_worthy_node` to treat block headers as statement boundaries, shifting where local
  declarations are emitted.
- **Deep-clone graph remapping**: AST graphs contain cyclic target references between warps and
  blocks. Clones must explicitly remap internal pointers to point within the cloned subgraph rather
  than pointing back to nodes in the source graph.
- **Compiler caching wrapper stale artifacts**: Rust build wrappers (such as `kache`) can return
  stale compilation units after rapid header or AST edits. Touch modified source files and bypass
  wrappers (`RUSTC_WORKSPACE_WRAPPER="" RUSTC_WRAPPER=""`) if rebuilds execute in less than 0.1s
  without picking up changes.
- **CLI required feature flag**: `cargo build --release` builds only the library target and does not
  update `target/release/luajit-ripper`. Always specify `--features cli`.
- **`should_skip_expression` must not reject `start` for non-adjacent predecessors**: Checking
  `find_warps_to(before, start)` against the immediately preceding block triggers false positives
  when a completed preceding `if ... end` joins into `start`, degrading `x = not cond and x` into
  `if cond then x = false end`. Only non-`start` blocks (`b != start`) indicate nesting here.
- **Read `loop_targets()` before calling `swap_loop_warp`**: `PrePassVisitor::swap_loop_warp` moves
  the loop warp from the loop-end block onto the loop-start block. Reading `block.block_warp()`
  afterward always returns the swapped jump instead of the loop warp, leaving `state.loops` empty
  and turning `UCLO` breaks inside `for` loops into premature `return`s.
