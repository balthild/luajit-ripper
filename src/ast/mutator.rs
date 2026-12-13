//! Cleanups that have to happen before the control flow can be rebuilt.
//!
//! This is a port of the `pre_pass` half of ljd's `ast/mutator.py`. The graph
//! the builder produces does not look quite like the source did:
//!
//! * A loop is opened by a jump at its top and counted down at its bottom. ljd
//!   expects the loop marker on the block the loop starts at, and a jump back
//!   from the block that closes it, so the two warps are exchanged.
//! * A `return` that only closes an upvalue is how LuaJIT compiles leaving a
//!   loop; it is turned back into the `break` or the inlined statement it was.
//! * A condition that was materialized into a register and then tested against
//!   itself gets a block of its own, so that the unwarper sees an ordinary
//!   `if`-shaped branch.
//! * A branch whose two targets turned out to be the same block is unreachable
//!   and becomes a branch on the constant `false`.

use oxc_allocator::Allocator;

use super::ext::*;
use super::helpers::{insert_table_record, is_equal};
use super::nodes::*;
use super::traverse::Visitor;
use crate::bytecode::SLOT_FALSE;

/// Rewrites the graph into the shape the later passes expect.
pub fn pre_pass<'a>(alloc: &'a Allocator, root: ArenaNode<'a>) {
    root.traverse(&mut PrePassVisitor::new(alloc));
}

/// Cleans up the tree once the control flow is structured.
///
/// This is a port of ljd's `primary_pass`: `if` statements nested in an `else`
/// become `elseif` chains, and assignments that only fill in fields of a table
/// are folded back into its constructor.
pub fn primary_pass<'a>(alloc: &'a Allocator, root: ArenaNode<'a>) {
    root.traverse(&mut MutatorVisitor { alloc });
}

// MARK: primary pass

struct MutatorVisitor<'a> {
    alloc: &'a Allocator,
}

impl<'a> Visitor<'a> for MutatorVisitor<'a> {
    fn visit(&mut self, node: ArenaNode<'a>) -> bool {
        if node.is_statements() {
            fill_constructors(self.alloc, node);
        }
        true
    }

    fn leave(&mut self, node: ArenaNode<'a>) {
        if node.is_if() {
            merge_elseif(self.alloc, node);
        }
    }
}

/// Turns an `if` that is the only statement of an `else` into an `elseif`.
fn merge_elseif<'a>(alloc: &'a Allocator, if_node: ArenaNode<'a>) {
    let else_contents = match &*if_node.borrow() {
        Node::If(inner) => inner.else_block.list_contents(),
        _ => return,
    };
    if else_contents.len() != 1 {
        return;
    }

    let Node::If(sub) = &*else_contents[0].borrow() else {
        return;
    };
    let (expression, then_block, sub_elseifs, sub_else_block) = (
        sub.expression,
        sub.then_block,
        sub.elseifs.iter().copied().collect::<Vec<_>>(),
        sub.else_block,
    );

    let entry = ArenaNode::new_elseif(
        alloc,
        ElseIf {
            expression,
            then_block,
            meta: Meta::default(),
        },
    );

    if let Node::If(inner) = &mut *if_node.borrow_mut() {
        inner.elseifs.push(entry);
        inner.elseifs.extend(sub_elseifs);
        inner.else_block = sub_else_block;
    }
}

// MARK: folding constructors

/// Folds `t.k = v` statements that follow `t = {}` into the constructor.
fn fill_constructors<'a>(alloc: &'a Allocator, statements: ArenaNode<'a>) {
    let contents = statements.list_contents();
    let mut patched: Vec<ArenaNode<'a>> = Vec::new();

    let mut index = 0usize;
    while index < contents.len() {
        let statement = contents[index];
        patched.push(statement);
        index += 1;

        let Node::Assignment(assignment) = &*statement.borrow() else {
            continue;
        };
        let expressions = assignment.expressions.list_contents();
        let Some(source) = expressions.first().copied() else {
            continue;
        };
        if !source.is_table_constructor() {
            continue;
        }

        let destinations = assignment.destinations.list_contents();
        let Some(destination) = destinations.first().copied() else {
            continue;
        };
        if destinations.len() != 1 {
            continue;
        }

        index += fill_constructor(alloc, destination, source, &contents[index..]);
    }

    statements.borrow_mut().list_set_contents(patched);
}

/// Folds the following field assignments into `constructor`.
///
/// Returns how many statements were consumed.
fn fill_constructor<'a>(
    alloc: &'a Allocator,
    table: ArenaNode<'a>,
    constructor: ArenaNode<'a>,
    statements: &[ArenaNode<'a>],
) -> usize {
    let mut consumed = 0;

    for statement in statements {
        let Node::Assignment(assignment) = &*statement.borrow() else {
            break;
        };

        let destinations = assignment.destinations.list_contents();
        if destinations.len() != 1 {
            break;
        }
        let Node::TableElement(element) = &*destinations[0].borrow() else {
            break;
        };
        let (element_table, element_key) = (element.table, element.key);
        if !is_equal(element_table, table, false) {
            break;
        }

        let expressions = assignment.expressions.list_contents();
        let Some(source) = expressions.first().copied() else {
            break;
        };
        if expressions.len() != 1 {
            break;
        }
        if source.has_same_table(table) {
            break;
        }

        if !insert_table_record(alloc, constructor, element_key, source, false) {
            break;
        }

        consumed += 1;
    }

    consumed
}

// MARK: swapping loop warps

struct LoopWarpSwapper<'a> {
    /// `(body, way_out)` of every loop seen so far in this function.
    loops: Vec<(ArenaNode<'a>, Option<ArenaNode<'a>>)>,
    /// `(statements, block)` holding an `UCLO` return, remembered so that it
    /// can be turned into a `break` once all the loops are known.
    jumps: Vec<(ArenaNode<'a>, ArenaNode<'a>)>,
}

struct PrePassVisitor<'a> {
    alloc: &'a Allocator,
    states: Vec<LoopWarpSwapper<'a>>,
}

impl<'a> PrePassVisitor<'a> {
    fn new(alloc: &'a Allocator) -> Self {
        PrePassVisitor {
            alloc,
            states: Vec::new(),
        }
    }

    fn state(&mut self) -> &mut LoopWarpSwapper<'a> {
        self.states
            .last_mut()
            .expect("a function is always entered")
    }

    /// Exchanges the warp of the block that closes a loop with the warp of the
    /// block the loop body starts after.
    ///
    /// `end_index` is the position of the block holding the loop warp, which
    /// ljd calls the end of the loop: for a numeric loop that is the block with
    /// the `FORL` in it.
    fn swap_loop_warp(&mut self, blocks: &mut [ArenaNode<'a>], end_index: usize, iterator: bool) {
        let Some(end) = blocks.get(end_index).copied() else {
            return;
        };
        let Some(warp) = end.block_warp() else {
            return;
        };

        let body = match warp.loop_targets() {
            Some((body, _)) if warp.is_iterator_warp() == iterator => body,
            _ => return,
        };

        let Some(body_index) = blocks.iter().position(|item| *item == body) else {
            return;
        };
        if body_index == 0 {
            return;
        }

        let Some(start) = blocks.get(body_index - 1).copied() else {
            return;
        };
        let Some(start_warp) = start.block_warp() else {
            return;
        };

        let expected = if iterator {
            UnconditionalWarpKind::Jump
        } else {
            UnconditionalWarpKind::Flow
        };
        // A generic loop opens with a jump to the test at its end, while a
        // numeric loop flows straight into its body.
        let expected_target = if iterator { end } else { body };
        let matches = match start_warp.jump_of() {
            Some((kind, target)) => kind == expected && target == Some(expected_target),
            None => false,
        };
        if !matches {
            return;
        }

        let end_addr = warp.borrow().addr();
        let start_addr = start_warp.borrow().addr();

        // The warp of the loop start becomes the jump back that closes the
        // loop; the loop marker takes its place. The addresses travel with the
        // nodes, so the debug information stays readable.
        if let Node::UnconditionalWarp(inner) = &mut *start_warp.borrow_mut() {
            inner.meta = Meta::new(end_addr.unwrap_or(0), inner.meta.line);
            inner.kind = UnconditionalWarpKind::Jump;
            inner.target = Some(start);
        }
        warp.borrow_mut()
            .set_meta(Meta::new(start_addr.unwrap_or(0), 0));

        end.borrow_mut().block_set_warp(start_warp);
        start.borrow_mut().block_set_warp(warp);
    }

    // MARK: unreachable branches

    /// Flows through a branch whose outcomes turned out to lead nowhere new.
    ///
    /// The true target leads through a chain of blocks that only hold a no-op
    /// until it reaches the false target, which means neither outcome of the
    /// original comparison could have changed where execution goes. The branch
    /// is replaced by a fallthrough into the false target, and the no-op chain
    /// is dropped.
    ///
    /// This diverges from ljd, which keeps the branch and points both of its
    /// targets at the same block. That shape leaves the condition with nowhere
    /// to leave through, so the `if` pass cannot tell it apart from real code
    /// and gives up on the whole function.
    fn simplify_unreachable_conditional_warps(
        &mut self,
        blocks: &mut Vec<ArenaNode<'a>>,
        index: usize,
    ) {
        let Some(block) = blocks.get(index).copied() else {
            return;
        };
        let Some(warp) = block.block_warp() else {
            return;
        };
        let Some((target, false_target, slot)) = warp.conditional_targets() else {
            return;
        };
        let Some(target) = target else {
            return;
        };
        let Some(false_target) = false_target else {
            return;
        };

        // Walk the chain of blocks the true target jumps through to the false
        // target. An empty block only forwards the jump, and so does a block
        // holding nothing but the placeholder the builder left for an empty
        // branch. Anything else is real code the later passes still need.
        let mut chain = vec![target];
        let mut current = target;
        let end_of_chain = loop {
            let Some(node_warp) = current.block_warp() else {
                return;
            };
            if !node_warp.is_jump() {
                return;
            }

            let contents = current.block_contents();
            if !contents.is_empty() && (contents.len() != 1 || !contents[0].is_placeholder_no_op())
            {
                return;
            }

            if current != target {
                break current;
            }

            let Some(next) = node_warp.jump_of().and_then(|(_, target)| target) else {
                return;
            };
            chain.push(next);
            current = next;
        };

        let node_warp = match end_of_chain.block_warp() {
            Some(warp) => warp,
            None => return,
        };
        let reaches_false = node_warp.jump_of().and_then(|(_, target)| target);
        if reaches_false != Some(false_target) {
            return;
        }

        // A condition stored in a register is part of an expression the later
        // passes still assemble, so it keeps the degenerate branch on the
        // constant `false`. Only a pure comparison, which decided nothing on
        // its own, is replaced by a fallthrough.
        if slot.is_some() {
            self.degenerate_unreachable_branch(blocks, target, end_of_chain, false_target, warp);
            return;
        }

        // Only a chain ahead of the walk can be dropped: a block the walk
        // already passed lives in the fixed list too, and dropping it there
        // would write it twice.
        let mut positions = Vec::with_capacity(chain.len());
        for chained in &chain {
            let Some(position) = blocks.iter().position(|item| *item == *chained) else {
                return;
            };
            if position <= index {
                return;
            }
            positions.push(position);
        }

        // The fallthrough has to land on the next block: anything further
        // would break the lists the later passes walk.
        let next_live = (index + 1..blocks.len())
            .map(|position| (position, blocks[position]))
            .find(|(position, _)| !positions.contains(position))
            .map(|(_, block)| block);
        if next_live != Some(false_target) {
            return;
        }

        // The branch decided nothing, so the block falls through into where
        // the false branch went. The condition dies with the warp; the block
        // keeps its statements.
        block
            .borrow_mut()
            .block_set_flow_to(self.alloc, false_target);
        if let Node::Block(inner) = &mut *false_target.borrow_mut() {
            inner.warpins_count = inner.warpins_count.saturating_sub(1);
        }

        positions.sort_unstable();
        for position in positions.into_iter().rev() {
            blocks.remove(position);
        }
    }

    /// Keeps a branch that led nowhere as a branch on the constant `false`.
    ///
    /// This is the shape ljd produces, and the expression pass relies on it
    /// to assemble conditions out of registers: dropping the branch would
    /// lose the `and` it still merges.
    fn degenerate_unreachable_branch(
        &mut self,
        blocks: &mut Vec<ArenaNode<'a>>,
        target: ArenaNode<'a>,
        end_of_chain: ArenaNode<'a>,
        false_target: ArenaNode<'a>,
        warp: ArenaNode<'a>,
    ) {
        let Some(old_index) = blocks.iter().position(|item| *item == end_of_chain) else {
            return;
        };
        let Some(next_block) = blocks.get(old_index + 1).copied() else {
            return;
        };

        if let Node::Block(inner) = &mut *next_block.borrow_mut() {
            inner.warpins_count += 1;
        }
        if let Node::Block(inner) = &mut *false_target.borrow_mut() {
            inner.warpins_count = inner.warpins_count.saturating_sub(1);
        }

        blocks.remove(old_index);

        // The block needs a condition again: the true branch now skips the
        // block that used to hold the `false` constant.
        let condition = ArenaNode::new_identifier(
            self.alloc,
            Identifier::new(
                self.alloc,
                IdentifierKind::Slot,
                SLOT_FALSE,
                Meta::default(),
            ),
        );
        let new_warp = ArenaNode::new_conditional_warp(
            self.alloc,
            ConditionalWarp {
                condition: Some(condition),
                true_target: Some(next_block),
                false_target: Some(false_target),
                slot: Some(SLOT_FALSE),
                meta: Meta::new(warp.borrow().addr().unwrap_or(0), 0),
            },
        );
        target.borrow_mut().block_set_warp(new_warp);

        if let Node::Block(inner) = &mut *target.borrow_mut() {
            inner.last_address += 1;
            if !inner.contents.is_empty() {
                inner.contents.remove(0);
            }
        }
    }

    // MARK: materialized conditions

    /// Inserts the block that reads the value a condition was stored in.
    ///
    /// LuaJIT evaluates a condition into a register of its own when the source
    /// used the value as well, as in `x = a < b`; the extra block keeps the
    /// graph a tree so that the unwarper can handle it.
    fn create_dummy_block(&self, block: ArenaNode<'a>, slot: u32) -> ArenaNode<'a> {
        let (address, index) = match &*block.borrow() {
            Node::Block(inner) => (inner.last_address, inner.index),
            _ => (0, 0),
        };

        let operand = ArenaNode::new_identifier(
            self.alloc,
            Identifier::new(self.alloc, IdentifierKind::Slot, slot, Meta::default()),
        );
        let destination = ArenaNode::new_identifier(
            self.alloc,
            Identifier::new(self.alloc, IdentifierKind::Slot, slot, Meta::default()),
        );
        let statement = ArenaNode::new_assignment(
            self.alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(self.alloc, vec![operand]),
                destinations: ArenaNode::new_variables(self.alloc, vec![destination]),
                kind: AssignmentKind::Normal,
                meta: Meta::default(),
            },
        );

        let false_target = block
            .block_warp()
            .and_then(|warp| warp.conditional_targets())
            .and_then(|(_, false_target, _)| false_target);

        let new_block = ArenaNode::new_block(
            self.alloc,
            Block::new(self.alloc, index + 1, address, address),
        );
        let flow = ArenaNode::new_unconditional_warp(
            self.alloc,
            UnconditionalWarp {
                kind: UnconditionalWarpKind::Flow,
                target: false_target,
                uclo_base: None,
                meta: Meta::default(),
            },
        );
        if let Node::Block(inner) = &mut *new_block.borrow_mut() {
            inner.warpins_count = 1;
            inner.contents.push(statement);
            inner.warp = Some(flow);
        }

        if let Some(warp) = block.block_warp()
            && let Node::ConditionalWarp(inner) = &mut *warp.borrow_mut()
        {
            inner.true_target = Some(new_block);
        }

        new_block
    }

    // MARK: walking blocks

    /// Remembers a `return` that only closes an upvalue, so that it can be
    /// turned into a `break` once the surrounding loops are known.
    fn note_uclo_return(&mut self, statements: ArenaNode<'a>, block: ArenaNode<'a>) {
        let Some(warp) = block.block_warp() else {
            return;
        };
        let target = warp.jump_of().and_then(|(_, target)| target);
        let Some(target) = target else {
            return;
        };

        // The block the return jumps to has to hold nothing but that return.
        let contents = target.block_contents();
        if contents.len() != 1 || !contents[0].is_return() {
            return;
        }

        if block.block_last().is_return() {
            return;
        }

        self.state().jumps.push((statements, block));
    }

    /// Walks the blocks of one statement list, fixing up the warps between
    /// them.
    ///
    /// The list can be shortened while it is being walked, exactly like ljd
    /// does: the index is only advanced by hand, so a removed block shifts the
    /// rest of the walk.
    fn visit_blocks(&mut self, node: ArenaNode<'a>) {
        let mut blocks = node.list_contents();
        let mut fixed: Vec<ArenaNode<'a>> = Vec::with_capacity(blocks.len());
        let mut index_shift = 0i64;

        let mut index = 0;
        while index < blocks.len() {
            let block = blocks[index];
            let original_index = block.block_index();
            let warp = block.block_warp();
            fixed.push(block);

            if let Node::Block(inner) = &mut *block.borrow_mut() {
                inner.index = (i64::from(inner.index) + index_shift) as u32;
            }

            let iterator = warp.is_iterator_warp();
            if iterator || warp.is_numeric_loop_warp() {
                let loop_targets = warp.and_then(|w| w.loop_targets());
                self.swap_loop_warp(&mut blocks, index, iterator);

                if let Some((body, way_out)) = loop_targets {
                    self.state().loops.push((body, way_out));
                }
                index += 1;
                continue;
            }

            let Some(warp) = warp else {
                index += 1;
                continue;
            };

            if warp.is_unconditional_warp_and(|inner| inner.is_uclo_jump())
                && index + 1 < blocks.len()
            {
                self.note_uclo_return(node, block);
            }

            if let Some((true_target, false_target, slot)) = warp.conditional_targets() {
                if true_target != false_target {
                    self.simplify_unreachable_conditional_warps(&mut blocks, index);
                } else if let Some(slot) = slot {
                    // The block that reads the condition has to be the one
                    // that follows, which is what ljd asserts. When it is not
                    // there is nothing sensible to add: the condition is not a
                    // value that was stored somewhere first.
                    let expected = original_index + 1;
                    let actual = false_target.map(|block| block.block_index());
                    if actual == Some(expected) {
                        let new_block = self.create_dummy_block(block, slot);
                        fixed.push(new_block);
                        index_shift += 1;
                    }
                }
            }

            index += 1;
        }

        node.borrow_mut().list_set_contents(fixed);
    }

    /// Finishes the `UCLO` returns of a function once all its loops are known.
    fn finish_function(&mut self) {
        let state = self.states.pop().expect("a function is always entered");

        for (statements, block) in state.jumps {
            let blocks = statements.list_contents();
            let Some(index) = blocks.iter().position(|item| *item == block) else {
                continue;
            };
            let Some(warp) = block.block_warp() else {
                continue;
            };
            let target = warp.jump_of().and_then(|(_, target)| target);
            let Some(target) = target else {
                continue;
            };

            // Prefer a `break` when this return leaves a loop that directly
            // encloses it.
            let mut use_break = false;
            for (start, end) in &state.loops {
                if *end == Some(target) {
                    use_break = blocks.iter().position(|item| *item == *start) < Some(index);
                    break;
                }
            }

            let statement = if use_break {
                ArenaNode::new(self.alloc, Node::Break)
            } else {
                let contents = target.block_contents();
                if contents.is_empty() {
                    continue;
                }
                let statement = contents[0];
                target.borrow_mut().block_clear();
                statement
            };

            let address = block.block_range().map(|(_, last)| last);
            block.borrow_mut().block_push(statement);
            statement
                .borrow_mut()
                .set_meta(Meta::new(address.unwrap_or(0), 0));

            if let Node::UnconditionalWarp(inner) = &mut *warp.borrow_mut() {
                inner.kind = UnconditionalWarpKind::Flow;
                inner.target = blocks.get(index + 1).copied();
            }
        }
    }
}

impl<'a> Visitor<'a> for PrePassVisitor<'a> {
    fn visit(&mut self, node: ArenaNode<'a>) -> bool {
        if node.is_function_definition() {
            self.states.push(LoopWarpSwapper {
                loops: Vec::new(),
                jumps: Vec::new(),
            });
        } else if node.is_statements() {
            self.visit_blocks(node);
        }

        true
    }

    fn leave(&mut self, node: ArenaNode<'a>) {
        if node.is_function_definition() {
            self.finish_function();
        }
    }
}

#[cfg(test)]
mod tests {
    use oxc_allocator::ArenaVec;

    use super::*;
    use crate::bytecode::DebugInfo;

    #[test]
    fn uclo_jump_to_loop_exit_becomes_break() {
        let arena = Allocator::default();
        let alloc = &arena;

        let loop_start = ArenaNode::new_block(alloc, Block::new(alloc, 0, 1, 1));
        let body = ArenaNode::new_block(alloc, Block::new(alloc, 1, 2, 2));
        let inner = ArenaNode::new_block(alloc, Block::new(alloc, 2, 3, 3));
        let loop_end = ArenaNode::new_block(alloc, Block::new(alloc, 3, 4, 4));
        let way_out = ArenaNode::new_block(alloc, Block::new(alloc, 4, 5, 5));

        let ret = ArenaNode::new_return(
            alloc,
            Return {
                returns: ArenaNode::new_expressions(alloc, []),
                meta: Meta::new(5, 0),
            },
        );
        way_out.borrow_mut().block_push(ret);
        way_out.borrow_mut().block_set_warp(ArenaNode::new_end_warp(
            alloc,
            EndWarp {
                target: None,
                meta: Meta::default(),
            },
        ));

        let iter_warp = ArenaNode::new_iterator_warp(
            alloc,
            IteratorWarp {
                variables: ArenaNode::new_variables(alloc, []),
                controls: ArenaNode::new_expressions(alloc, []),
                body: Some(body),
                way_out: Some(way_out),
                meta: Meta::default(),
            },
        );
        loop_end.borrow_mut().block_set_warp(iter_warp);

        let uclo_jump = ArenaNode::new_unconditional_warp(
            alloc,
            UnconditionalWarp {
                kind: UnconditionalWarpKind::Jump,
                target: Some(way_out),
                uclo_base: Some(0),
                meta: Meta::default(),
            },
        );
        inner.borrow_mut().block_set_warp(uclo_jump);

        body.borrow_mut().block_set_flow_to(alloc, inner);

        let start_jump = ArenaNode::new_unconditional_warp(
            alloc,
            UnconditionalWarp {
                kind: UnconditionalWarpKind::Jump,
                target: Some(loop_end),
                uclo_base: None,
                meta: Meta::default(),
            },
        );
        loop_start.borrow_mut().block_set_warp(start_jump);

        let statements =
            ArenaNode::new_statements(alloc, [loop_start, body, inner, loop_end, way_out]);
        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, []),
                statements,
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(DebugInfo::new_in(alloc)),
                instruction_count: 6,
                meta: Meta::default(),
            },
        );

        pre_pass(alloc, root);

        assert_eq!(inner.block_contents().len(), 1);
        assert!(inner.block_contents()[0].is_break());
        assert_eq!(way_out.block_contents().len(), 1);
        assert!(way_out.block_contents()[0].is_return());
    }
}
