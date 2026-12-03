# Information Preservation and CFG Restructuring

Accurate control flow reconstruction depends on retaining bytecode-level structural evidence across
the transformation passes. Dropping evidence early forces downstream passes to guess shapes from
ambiguous CFG topologies, leading to regressions or miscompilations.

## Evidence Preservation Principles

1. **Preserve evidence in builder, don't guess in unwarper**: When a bytecode sequence has an
   unambiguous meaning (e.g. `JMP` jumping to the contiguous next instruction representing an empty
   branch), record that fact at construction time rather than attempting topological
   pattern-matching downstream.
2. **Dual-track branch simplification**:
   - Pure comparison branches (`slot == None`) with empty target chains can safely flow through to
     the fallthrough block, discarding the branch and unreferenced empty blocks.
   - Register-backed condition branches (`slot == Some(_)`) must preserve degenerate branch
     structures (`SLOT_FALSE`) because downstream expression combiners (`unwarp_expressions`)
     require the condition block to reconstruct short-circuiting logical operations (`and`/`or`).
3. **Marker block semantics**:
   - Placeholder no-op blocks (`is_placeholder: true`) and end-warp blocks indicate structural
     boundaries, not nested statement regions. They must not be treated as opening new `if` regions
     in `unwarp_if_region`.
   - When skipping a placeholder jump block in `unwarp_if_region`, its warp must be converted to
     `Flow` targeting its successor, and its statement contents emptied, so that subsequent
     `glue_flows` can stitch the blocks together without encountering stray non-flow warps.

## Upvalue Register Lifetimes (`UCLO`)

In LuaJIT 2.1, the `UCLO` instruction closes open upvalues at or above a given register base address
(`A`). Once closed, the parent function may reuse those register slots for unrelated variables.

- **Segment tracking**: Each `UCLO` with `slot >= base` marks a lifetime boundary. A captured
  register's lifetime is split into discrete segments:
  - Inside a block: Tracked via `Block.uclo_closes: ArenaVec<(addr, base)>`.
  - On block transitions: Tracked via `UnconditionalWarp.uclo_base: Option<u32>`.
- **Per-segment naming**: Each discrete live segment receives an independent identifier name
  (`captured{level}_{slot}_{segment_index}`). Downstream local variable markers key known
  declarations on `(slot, name)` rather than slot index alone, preventing name collision and
  improper variable sharing across scopes.
- **Closure binding**: `FNEW` instructions bind closures to the exact register segment active at the
  instantiation address (`creation_addr`).

## Tail Calls and Dead Code

- A block terminating with a tail call (`Return` wrapping a `FunctionCall`) followed by an
  unconditional jump to a shared exit represents a terminal statement sequence.
- Downstream blocks preceding the shared exit are strictly unreachable in the source representation
  and are safely omitted from statement reconstruction.
