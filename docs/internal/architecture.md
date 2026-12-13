# Pipeline Architecture

The decompiler translates raw LuaJIT 2.1 bytecode dumps into Lua source text through a multi-pass
pipeline.

```
Bytecode (.ljbc)
  │
  ▼
bytecode::parse -- Chunk, Prototype, Constants, Ins (AD/ABC layout)
  │
  ▼
ast::builder::build -- Block graph, warps, initial statements
  │
  ▼
ast::mutator::pre_pass -- Loop warp swapping, unreachable branch simplification
  │
  ▼
ast::locals::mark_locals(false) -- Initial local variable detection
  │
  ▼
ast::upvalues::link_upvalues -- Upvalue naming and parent register freeze
  │
  ▼
ast::slotworks::eliminate_temporary -- Temporary register inlining
  │
  ▼
ast::unwarper::unwarp_chunk -- Control flow restructuring
  │   ├── fix_loops (x2)
  │   ├── unwarp_expressions (x2)
  │   ├── verify_no_loops (x2)
  │   ├── unwarp_ifs
  │   ├── cleanup_ast
  │   ├── glue_flows
  │   ├── trim_redundant_returns
  │   └── slotworks::simplify_ast
  │
  ▼
ast::locals::mark_local_definitions (x2) + ast::mutator::primary_pass
  │
  ▼
lua::writer::write_function -- Emits Lua source text
```

## Node Model (`src/ast/nodes.rs`, `src/ast/accessors.rs`)

- All AST nodes are arena-allocated (`oxc_allocator::Allocator`).
- Typed constructors live as associated functions on `ArenaNode` (`new_statements`, `new_primitive`,
  `new_assignment`, `new_block`, etc.), hiding whether a variant stores its payload inline inside
  `Node` (<= 24 bytes, avoiding double allocation without inflating `size_of::<Node>()`) or boxed in
  `ArenaBox` (> 24 bytes). There are no free constructor functions.
- `ArenaNode` is `struct { inner: &'a RefCell<Node<'a>> }`. Identity is `ArenaNode::key()`
  (`RefCell::as_ptr().addr()`).
- `AsNode<'a>` is implemented for `Node`, `ArenaNode`, `&T`, and `Option<T>` for read-only queries
  (`NodeKindExt`, `NodeAccessorExt`, `NodeBlockExt`, `NodeListExt`).
- All single-node mutators are inherent `&mut self` methods on `Node`: `set_target`, `set_meta`,
  `mark_error`, `mark_failure`, `list_set_contents`, `block_set_contents`, `block_set_warp`. Callers
  with `ArenaNode` write `node.borrow_mut().<mutator>(..)`, keeping `RefCell` mutable borrow
  boundaries explicit and preventing silent no-op writes on `Option`.
- `ArenaNode` inherent methods are limited to identity (`key`), borrowing (`borrow`/`borrow_mut`),
  typed constructors (`new_*`), and graph-level traversals (`traverse`, `iter_nodes`, `deep_clone`,
  `functions`).
- `Block.meta.addr` must stay 0. `Node::addr()` feeds `locals::process_worthy_node`, which treats
  any node with an address as a statement boundary; giving blocks non-zero addresses shifts where
  locals are named.

## Control Flow Graph and Warps

Every block ends with an optional warp node representing control flow:

- `ConditionalWarp`: Branch with condition, `true_target` (fallthrough), and `false_target` (jump).
  `warp_target()` / `warp_target_or_end()` return `false_target` (the jumping branch target); use
  `false_target()` or `conditional_targets()` to read conditional branch targets explicitly.
- `UnconditionalWarp`: Unconditional transfer with `kind: Flow` (fallthrough to contiguous next
  block) or `kind: Jump` (target-directed jump). Also carries optional `uclo_base` for closures.
- `EndWarp`: Block terminates control flow without outgoing edge.
- `IteratorWarp` / `NumericLoopWarp`: Loop header warps tracking body and way-out targets.

## Unwarper Invariants

- `glue_flows`: Concatenates block contents along the fallthrough chain. Requires every flow target
  to be exactly the contiguous next block in the slice.
- `cleanup_ast`: Merges single-predecessor fallthrough blocks. Requires single flow predecessor and
  continuous ordering.
- `remove_processed_blocks`: Prunes blocks consumed by structured statements (`if`, loops).
  Boundaries must preserve list continuity.
