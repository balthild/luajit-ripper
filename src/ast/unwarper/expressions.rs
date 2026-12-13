//! Turning short circuit branches back into `and`/`or` expressions.
//!
//! This is a port of the expression half of ljd's `ast/unwarper.py`.
//!
//! A logical expression is compiled into branches that skip the rest of it:
//! `a and b` evaluates `a` and jumps past `b` when `a` is false, while `a or b`
//! jumps past `b` when `a` is true. What is left in the graph is a small region
//! with a true terminator, a false terminator and an end, which this pass
//! recognizes and turns back into an expression.
//!
//! The terminator of a region is the block it leaves through when the
//! expression succeeds or fails. The last block of a region is special: both of
//! its branches point at a terminator, so it has no subexpression of its own
//! and only contributes its condition. That is where the recursion stops.
//!
//! The tricky part is deciding where a subexpression ends. ljd's answer is to
//! be greedy: a subexpression takes as many blocks as it can, stopping only
//! where the operator to its right changes. [`unwarp_expression`] is what does
//! that.

use std::collections::HashSet;

use oxc_allocator::{Allocator, ArenaVec};

use super::super::ext::*;
use super::super::helpers::is_equal;
use super::super::nodes::*;
use super::super::slotworks;
use super::*;
use crate::error::{Error, Result};

// MARK: entry point

/// Replaces every short circuit region of a block list with an expression.
pub fn unwarp_expressions<'a>(
    alloc: &'a Allocator,
    blocks: Vec<ArenaNode<'a>>,
    recovery: &RecoveryState,
) -> Result<Vec<ArenaNode<'a>>> {
    let mut blocks = blocks;
    let mut pack: Vec<Expression<'a>> = Vec::new();
    let mut packed: HashSet<ArenaNode<'a>> = HashSet::new();

    let mut start_index = 0usize;
    let mut end_index = 0usize;

    while start_index + 1 < blocks.len() {
        let start = blocks[start_index];

        if let Some(warp) = start.block_warp() {
            let borrowed = warp.borrow();
            if borrowed.is_flow() {
                start_index += 1;
                continue;
            }
            // A jump that already holds statements can end an expression that
            // started earlier, so it is only skipped when it cannot.
            if borrowed.is_jump()
                && start_index > 0
                && !start.block_contents().is_empty()
                && (start_index != end_index || !start.contains_primitive_condition())
            {
                start_index += 1;
                end_index += 1;
                continue;
            }
        }

        let Some((body, end, next_index)) = extract_if_body(start_index, &blocks, None) else {
            return Err(Error::Unsupported(
                "goto statements are not supported".to_string(),
            ));
        };
        end_index = next_index;

        if start_index > 0 && body.len() == 1 && body[0].block_warpins() == 0 {
            // An unreachable branch only tests a constant, so nothing that
            // could be an expression was skipped.
            let is_constant = body[0]
                .block_last()
                .is_assignment_and(|inner| inner.expressions.list_last().is_primitive());
            if is_constant && start_index + 1 < blocks.len() {
                start_index += 1;
                continue;
            }
        }

        let mut known_blocks: HashSet<ArenaNode<'a>> = HashSet::new();
        let found = find_expressions(start, &body, end, 0, &mut known_blocks);

        // A region the matcher cannot read is left as it is and stepped over:
        // whatever it holds is written as plain statements rather than as an
        // expression of the enclosing one.
        let (expressions, unused) = match found {
            Ok(found) => found,
            Err(error) => {
                if !recovery.is_on() {
                    return Err(error);
                }
                recovery.report();
                start.mark_error();
                (Vec::new(), Vec::new())
            }
        };

        if expressions.is_empty() {
            start_index += 1;
            continue;
        }

        // A block belongs to exactly one expression.
        for expression in &expressions {
            if !packed.insert(expression.block) {
                return Err(internal("a block was packed into two expressions"));
            }
        }

        let furthest_end = find_furthest_end(&expressions);
        if furthest_end != end {
            end_index = blocks
                .iter()
                .position(|item| *item == furthest_end)
                .ok_or_else(|| internal("an expression ends outside its region"))?;
        }

        if !unused.is_empty() {
            let expression_start_index = blocks
                .iter()
                .position(|item| *item == expressions[0].start)
                .ok_or_else(|| internal("an expression starts outside its region"))?;
            if expression_start_index > start_index + 1 {
                // The gap may hold expressions that were skipped over, so they
                // are packed too; otherwise they would be lost.
                let mut missed = Vec::new();
                for entry in &unused {
                    for index in start_index + 1..end_index.saturating_sub(1) {
                        if index < blocks.len() && entry.block == blocks[index] {
                            missed.push(entry.clone());
                            break;
                        }
                    }
                }
                pack.extend(missed.into_iter().rev());
            }
        }

        pack.extend(expressions.into_iter().rev());
        start_index = end_index;
    }

    unwarp_expressions_pack(alloc, &mut blocks, &pack, recovery)?;
    Ok(blocks)
}

// MARK: expressions

/// One region that turned out to be an expression.
#[derive(Clone)]
struct Expression<'a> {
    /// The block the value is computed in.
    block: ArenaNode<'a>,
    /// The block the region starts at.
    start: ArenaNode<'a>,
    /// The block the region ends at.
    end: ArenaNode<'a>,
    /// What that register is, once it is known.
    slot_type: Option<IdentifierKind>,
    /// The identifier the value is written into.
    slot_ref: Option<ArenaNode<'a>>,
    /// Whether the result has to be checked before it is inlined.
    needs_validation: bool,
}

/// The end of the expression that reaches furthest.
fn find_furthest_end<'a>(expressions: &[Expression<'a>]) -> ArenaNode<'a> {
    let mut furthest = expressions[0].end;
    for expression in &expressions[1..] {
        if expression.end.block_index() > furthest.block_index() {
            furthest = expression.end;
        }
    }
    furthest
}

enum SubCheck<'a> {
    Accepted(usize),
    ReturnExistingUnused,
    ReturnUnused(Vec<Expression<'a>>),
}

enum StepFlow<'a> {
    Next,
    Continue,
    Break,
    ReturnOk((Vec<Expression<'a>>, Vec<Expression<'a>>)),
}

struct ScanState<'a> {
    start: ArenaNode<'a>,
    end: ArenaNode<'a>,
    level: usize,
    slot: Option<u32>,
    slot_type: Option<IdentifierKind>,
    slot_ref: Option<ArenaNode<'a>>,
    slot_assignments: Vec<ArenaNode<'a>>,
    expressions: Vec<Expression<'a>>,
    unused: Vec<Expression<'a>>,
    is_local: bool,
    sure_expression: Option<bool>,
    needs_validation: bool,
    block: ArenaNode<'a>,
}

impl<'a> ScanState<'a> {
    fn new(start: ArenaNode<'a>, body: &[ArenaNode<'a>], end: ArenaNode<'a>, level: usize) -> Self {
        let (slot, slot_type, slot_ref) = simple_local_assignment_slot(body);
        ScanState {
            start,
            end,
            level,
            slot,
            slot_type,
            slot_ref,
            slot_assignments: Vec::new(),
            expressions: Vec::new(),
            unused: Vec::new(),
            is_local: false,
            sure_expression: None,
            needs_validation: false,
            block: start,
        }
    }

    fn handle_conditional(&mut self, i: &mut usize) -> StepFlow<'a> {
        let Some(warp) = self.block.block_warp() else {
            return StepFlow::Break;
        };

        let conditional = {
            let borrowed = warp.borrow();
            if let Node::ConditionalWarp(inner) = &*borrowed {
                Some((
                    inner.condition,
                    inner.false_target == Some(self.end),
                    inner.slot,
                    inner.true_target,
                ))
            } else {
                if borrowed.is_jump()
                    && self.block == self.start
                    && self.block.block_contents().is_empty()
                {
                    let unused = std::mem::take(&mut self.expressions);
                    return StepFlow::ReturnOk((Vec::new(), unused));
                }
                None
            }
        };

        if let Some((condition, is_end, block_slot, true_target)) = conditional {
            let is_binop = condition.is_binary_operator();
            let block_slot_value = block_slot.or(self.slot);

            if is_end {
                if is_binop {
                    let expressions = std::mem::take(&mut self.expressions);
                    let unused = std::mem::take(&mut self.unused);
                    return StepFlow::ReturnOk((expressions, unused));
                }
                if self.slot.is_none()
                    && let Some(block_slot_value) = block_slot_value
                {
                    self.slot = Some(block_slot_value);
                    self.slot_type = Some(IdentifierKind::Slot);
                    self.slot_ref = Some(self.block);
                    if self.sure_expression.is_none() {
                        self.sure_expression = Some(true);
                    }
                } else if self.slot != block_slot_value {
                    self.sure_expression = Some(false);
                    return StepFlow::Continue;
                } else if self.sure_expression.is_none() {
                    self.sure_expression = Some(true);
                }
            } else if let Some(true_target) = true_target {
                // `x = y and z` leaves the condition in a register of its own
                // and tests it with a no-op branch.
                let contents = true_target.block_contents();
                let is_noop_case = contents.len() == 1
                    && contents[0].is_no_op()
                    && true_target.is_block_and(|inner| inner.warp.is_unconditional_warp());
                if is_noop_case {
                    self.sure_expression = Some(true);
                    self.needs_validation = true;
                    self.slot_ref = Some(self.block);
                    *i += 1;
                    return StepFlow::Continue;
                }
            }
        }

        StepFlow::Next
    }

    fn handle_block_assignment(&mut self) -> Result<StepFlow<'a>> {
        let contents = self.block.block_contents();
        if contents.is_empty() {
            return Ok(StepFlow::Continue);
        }
        if self.block != self.start && contents.len() > 1 {
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }

        let assignment = *contents.last().expect("checked above");
        if !assignment.is_assignment() {
            if self.block == self.start {
                return Ok(StepFlow::Continue);
            }
            if assignment.is_no_op() {
                let target = self
                    .block
                    .block_warp()
                    .and_then(|warp| warp.warp_target_or_end());
                if target != Some(self.end) {
                    return Ok(StepFlow::Continue);
                }
            }
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }

        let destination_count_and_first = match &*assignment.borrow() {
            Node::Assignment(inner) => inner
                .destinations
                .borrow()
                .list()
                .map(|items| (items.len(), items.first().copied()))
                .unwrap_or((0, None)),
            _ => unreachable!(),
        };
        if destination_count_and_first.0 != 1 {
            if self.block == self.start {
                return Ok(StepFlow::Continue);
            }
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }
        if self.block.block_warpins() == 0 && self.level > 0 {
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }

        let destination = destination_count_and_first.1.expect("len == 1");
        let Some((kind, slot_number)) = destination.identifier_kind_and_slot() else {
            if self.block == self.start {
                return Ok(StepFlow::Continue);
            }
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        };

        if self.block.block_warp().is_conditional_warp() {
            if self.block == self.start {
                return Ok(StepFlow::Continue);
            }
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }
        if self.sure_expression == Some(false) {
            return Ok(StepFlow::ReturnOk((
                std::mem::take(&mut self.expressions),
                std::mem::take(&mut self.unused),
            )));
        }

        match self.slot {
            None => {
                // If every encounter is a local, the first one is a local too.
                if kind == IdentifierKind::Local {
                    self.is_local = true;
                } else if kind == IdentifierKind::Upvalue {
                    let unused = std::mem::take(&mut self.expressions);
                    return Ok(StepFlow::ReturnOk((Vec::new(), unused)));
                }

                self.slot_assignments.push(assignment);
                self.slot = Some(slot_number);
                self.slot_type = Some(kind);
                self.slot_ref = Some(destination);
            }
            Some(existing) if existing == slot_number => {
                self.slot_assignments.push(assignment);
                self.slot_type = Some(kind);
                self.slot_ref = Some(destination);

                if kind == IdentifierKind::Upvalue {
                    let unused = std::mem::take(&mut self.expressions);
                    return Ok(StepFlow::ReturnOk((Vec::new(), unused)));
                }
            }
            Some(_) => {
                if self.block == self.start {
                    return Err(internal("the first block of an expression has no value"));
                }
                let unused = std::mem::take(&mut self.expressions);
                return Ok(StepFlow::ReturnOk((Vec::new(), unused)));
            }
        }

        Ok(StepFlow::Next)
    }

    fn finalize(
        mut self,
        body: &[ArenaNode<'a>],
        extbody: &[ArenaNode<'a>],
        known_blocks: &HashSet<ArenaNode<'a>>,
    ) -> (Vec<Expression<'a>>, Vec<Expression<'a>>) {
        let Some(slot) = self.slot else {
            return (Vec::new(), self.expressions);
        };

        let (true_terminator, _false, _body) = get_terminators(body);

        if self.sure_expression.is_none() {
            if true_terminator.is_some() {
                self.sure_expression = Some(true);
            }

            if !self.expressions.is_empty() && known_blocks.contains(&self.block) {
                let block_warp = self.block.block_warp();
                let matching_end_warp = self.expressions.iter().any(|expression| {
                    match (expression.end.block_warp(), block_warp) {
                        (Some(a), Some(b)) => a == b,
                        _ => false,
                    }
                });
                if !matching_end_warp {
                    // It may be better off as a plain `if`.
                    self.needs_validation = true;
                    self.sure_expression = Some(true);
                }
            }
        }

        if self.sure_expression != Some(true)
            && self.is_local
            && !local_can_be_expression(self.start, &self.slot_assignments, slot)
        {
            return (self.expressions, self.unused);
        }

        // ljd also checks whether the end is an `EndWarp` here, but `end` is a
        // block, so that half of the condition never fires; only the position of
        // the block matters.
        let is_last = extbody
            .iter()
            .position(|item| *item == self.block)
            .map(|index| index + 1 == extbody.len())
            .unwrap_or(true);
        if self.sure_expression != Some(true) && !known_blocks.contains(&self.block) && !is_last {
            return (self.expressions, self.unused);
        }

        self.expressions.push(Expression {
            block: self.block,
            start: self.start,
            end: self.end,
            slot_type: self.slot_type,
            slot_ref: self.slot_ref,
            needs_validation: self.needs_validation,
        });
        (self.expressions, self.unused)
    }
}

fn validate_subexpressions<'a>(
    extbody: &[ArenaNode<'a>],
    subs: &[Expression<'a>],
    current_i: usize,
) -> Result<SubCheck<'a>> {
    let furthest_end = find_furthest_end(subs);
    let new_i = extbody
        .iter()
        .position(|item| *item == furthest_end)
        .ok_or_else(|| internal("a subexpression ends outside its region"))?;
    if new_i <= current_i {
        return Err(internal("a subexpression does not make progress"));
    }

    // A local, or anything that is not an assignment, means this was an
    // `if` after all and not an expression.
    for sub in subs {
        if sub.slot_type == Some(IdentifierKind::Local) {
            return Ok(SubCheck::ReturnExistingUnused);
        }

        let sub_start_i = extbody
            .iter()
            .position(|item| *item == sub.start)
            .ok_or_else(|| internal("a subexpression starts outside its region"))?;
        let sub_end_i = extbody
            .iter()
            .position(|item| *item == sub.end)
            .ok_or_else(|| internal("a subexpression ends outside its region"))?;
        for sub_block in &extbody[sub_start_i..sub_end_i] {
            let has_other = sub_block
                .block_contents()
                .iter()
                .any(|item| !item.is_assignment());
            if has_other {
                return Ok(SubCheck::ReturnUnused(subs.to_vec()));
            }
        }
    }

    Ok(SubCheck::Accepted(new_i))
}

/// Looks for the expression that starts at `start` and ends at `end`.
///
/// Returns the parts of the expression, innermost first, and the regions that
/// were looked at but turned out not to be expressions.
fn find_expressions<'a>(
    start: ArenaNode<'a>,
    body: &[ArenaNode<'a>],
    end: ArenaNode<'a>,
    level: usize,
    known_blocks: &mut HashSet<ArenaNode<'a>>,
) -> Result<(Vec<Expression<'a>>, Vec<Expression<'a>>)> {
    known_blocks.insert(start);
    add_warps_to_known_blocks(start, known_blocks);

    // A local that is assigned a comparison is an expression as well, as in
    // `local a = x ~= "b"`.
    let mut state = ScanState::new(start, body, end, level);
    let extbody: Vec<ArenaNode<'a>> = std::iter::once(start).chain(body.iter().copied()).collect();

    let mut i = 0usize;
    while i < extbody.len() {
        let current_i = i;
        i += 1;
        state.block = extbody[current_i];

        if known_blocks.contains(&state.block) {
            add_warps_to_known_blocks(state.block, known_blocks);
        }

        // A conditional of its own is processed first and then skipped over.
        let mut subs: Vec<Expression<'a>> = Vec::new();
        let mut subs_unused: Vec<Expression<'a>> = Vec::new();

        if let Some(branch_end) = find_branching_end(&extbody[current_i..])
            && let Some(be_index) = extbody.iter().position(|item| *item == branch_end)
        {
            i = be_index;

            let (found, skipped) = find_expressions(
                state.block,
                &extbody[current_i + 1..be_index],
                branch_end,
                level + 1,
                known_blocks,
            )?;
            subs = found;
            subs_unused = skipped;
        }

        if !subs.is_empty() {
            match validate_subexpressions(&extbody, &subs, current_i)? {
                SubCheck::ReturnExistingUnused => return Ok((state.expressions, state.unused)),
                SubCheck::ReturnUnused(unused) => return Ok((state.expressions, unused)),
                SubCheck::Accepted(new_i) => {
                    subs.extend(state.expressions);
                    state.expressions = subs;
                    i = new_i;
                    continue;
                }
            }
        } else if !subs_unused.is_empty() {
            subs_unused.extend(state.unused);
            state.unused = subs_unused;
        } else if i > current_i + 1 {
            // Some subexpressions may not have been checked yet.
            i = current_i + 1;
        }

        match state.handle_conditional(&mut i) {
            StepFlow::Next => {}
            StepFlow::Continue => continue,
            StepFlow::Break => break,
            StepFlow::ReturnOk(pair) => return Ok(pair),
        }

        match state.handle_block_assignment()? {
            StepFlow::Next => {}
            StepFlow::Continue => continue,
            StepFlow::Break => break,
            StepFlow::ReturnOk(pair) => return Ok(pair),
        }
    }

    Ok(state.finalize(body, &extbody, known_blocks))
}

// MARK: expression slots

/// Whether a local that is only assigned constants may still become an
/// expression.
fn local_can_be_expression<'a>(
    start: ArenaNode<'a>,
    slot_assignments: &[ArenaNode<'a>],
    slot: u32,
) -> bool {
    if slot_assignments.len() != 2 {
        return false;
    }
    let start_contents = start.block_contents();
    if start.block_index() != 0 && start_contents.is_empty() {
        return false;
    }

    let previous = slot_assignments[slot_assignments.len() - 2];
    let value = match &*previous.borrow() {
        Node::Assignment(inner) => inner.expressions.list_first(),
        _ => None,
    };
    let Some(value) = value else {
        return false;
    };

    if !value.is_constant() && !value.is_primitive_true() {
        return false;
    }

    // Assigning nil to the same register first means the value is read after it
    // was cleared, so the assignment cannot move into the expression.
    if let Some(last) = start_contents.last().copied()
        && let Node::Assignment(inner) = &*last.borrow()
        && inner.expressions.list_first().is_primitive_nil()
    {
        for destination in inner.destinations.list_contents() {
            if let Node::Identifier(identifier) = &*destination.borrow()
                && identifier.slot == slot
            {
                return false;
            }
        }
    }

    true
}

/// Adds the blocks a warp can lead to to the known set.
fn add_warps_to_known_blocks<'a>(node: ArenaNode<'a>, known: &mut HashSet<ArenaNode<'a>>) {
    let Some(warp) = node.block_warp() else {
        return;
    };
    for target in warp.borrow().block_targets() {
        known.insert(target);
    }
}

/// The register a two block expression writes into.
fn simple_local_assignment_slot<'a>(
    body: &[ArenaNode<'a>],
) -> (Option<u32>, Option<IdentifierKind>, Option<ArenaNode<'a>>) {
    if body.len() != 2 {
        return (None, None, None);
    }

    let (Some(true_terminator), _false, _rest) = get_terminators(body) else {
        return (None, None, None);
    };

    let contents = true_terminator.block_contents();
    let Some(assignment) = contents.first().copied() else {
        return (None, None, None);
    };
    let destination = match &*assignment.borrow() {
        Node::Assignment(inner) => inner.destinations.list_first(),
        _ => None,
    };
    let Some(destination) = destination else {
        return (None, None, None);
    };

    match &*destination.borrow() {
        Node::Identifier(identifier) => (
            Some(identifier.slot),
            Some(identifier.kind),
            Some(destination),
        ),
        Node::TableElement(element) => {
            let table = element.table;
            match &*table.borrow() {
                Node::Identifier(identifier) => {
                    (Some(identifier.slot), Some(identifier.kind), Some(table))
                }
                _ => (None, None, None),
            }
        }
        _ => (None, None, None),
    }
}

/// The two assignments that mark a region as a short circuit expression.
///
/// A region ends with `slot = true` followed by `slot = false`, which is how
/// the compiler writes the result of a logical expression.
fn get_terminators<'a>(
    body: &[ArenaNode<'a>],
) -> (
    Option<ArenaNode<'a>>,
    Option<ArenaNode<'a>>,
    Vec<ArenaNode<'a>>,
) {
    if body.len() < 2 {
        return (None, None, body.to_vec());
    }

    let last = body[body.len() - 1];
    let contents = last.block_contents();
    if contents.len() != 1 {
        return (None, None, body.to_vec());
    }
    let is_true =
        contents[0].is_assignment_and(|inner| inner.expressions.list_first().is_primitive_true());
    if !is_true {
        return (None, None, body.to_vec());
    }

    let previous = body[body.len() - 2];
    let contents = previous.block_contents();
    if contents.len() != 1 {
        return (None, None, body.to_vec());
    }

    let value = match &*contents[0].borrow() {
        Node::Assignment(inner) => inner.expressions.list_first(),
        _ => Some(contents[0]),
    };
    if !value.is_primitive_false() {
        return (None, None, body.to_vec());
    }
    (Some(last), Some(previous), body[..body.len() - 2].to_vec())
}

// MARK: packing

/// Writes the expressions the scan found back into the graph.
///
/// The parts are processed in reverse, because replacing an expression changes
/// the graph the outer ones refer to.
fn unwarp_expressions_pack<'a>(
    alloc: &'a Allocator,
    blocks: &mut Vec<ArenaNode<'a>>,
    pack: &[Expression<'a>],
    recovery: &RecoveryState,
) -> Result<()> {
    let mut replacements = ReplacementMap::new();

    for (index, expression) in pack.iter().rev().enumerate() {
        let end = replacements.resolve(expression.end);
        let start = expression.start;
        let block = replacements.resolve(expression.block);

        let Some(start_index) = blocks.iter().position(|item| *item == start) else {
            continue;
        };
        let Some(end_index) = blocks.iter().position(|item| *item == end) else {
            continue;
        };

        let (skip_expression, is_special) = should_skip_expression(
            expression,
            index,
            start,
            block,
            &blocks[..start_index],
            &blocks[start_index + 1..end_index],
            blocks,
        );
        if skip_expression {
            continue;
        }

        let body = blocks[start_index + 1..end_index].to_vec();
        if let Err(error) = unwarp_logical_expression(alloc, start, end, &body) {
            // The subexpression is left as it was found, so what it holds is
            // written as separate statements.
            if !recovery.is_on() {
                return Err(error);
            }
            recovery.report();
            start.mark_error();
        }

        if is_special {
            let contents = start.block_contents();
            let Some(last) = contents.last().copied() else {
                continue;
            };
            if !special_case_is_equivalent(last) {
                start.borrow_mut().block_pop();
                continue;
            }
        }

        // The subexpression is gone; the flow now goes straight to its end.
        start.borrow_mut().block_set_flow_to(alloc, end);

        if end_index - start_index > 2 {
            eliminate_body_temporaries(alloc, &blocks[start_index + 1..end_index])?;
        }

        blocks.drain(start_index + 1..end_index);

        let end_warps = find_warps_to(blocks, end);
        if !end_warps.contains(&start) {
            return Err(internal("an expression does not end where it claims to"));
        }

        if start_index > 0 {
            let preceding = blocks[start_index - 1];
            let jumps_into_body = preceding
                .block_warp()
                .filter(|warp| warp.is_unconditional_warp())
                .and_then(|warp| warp.warp_target())
                .and_then(|target| blocks.iter().position(|item| *item == target))
                .is_some_and(|index| index > start_index && index + 1 < end_index);
            if jumps_into_body {
                continue;
            }
        }

        merge_or_simplify_expression_blocks(
            alloc,
            blocks,
            start_index,
            start,
            end,
            end_warps.len() == 1,
            &mut replacements,
        )?;
    }

    Ok(())
}

fn should_skip_expression<'a>(
    expression: &Expression<'a>,
    index: usize,
    start: ArenaNode<'a>,
    block: ArenaNode<'a>,
    before: &[ArenaNode<'a>],
    body: &[ArenaNode<'a>],
    blocks: &[ArenaNode<'a>],
) -> (bool, bool) {
    let mut is_special = false;
    let mut skip_expression = block == start && block.block_warp().is_jump();

    if expression.needs_validation {
        // A long chain of assignments to the same register is an `if`.
        let mut num_assignments = 0;
        for b in body {
            for statement in b.block_contents() {
                let borrowed = statement.borrow();
                let Node::Assignment(inner) = &*borrowed else {
                    continue;
                };
                let destinations = inner.destinations.list_contents();
                let expressions = inner.expressions.list_contents();
                if destinations.len() != 1 || expressions.len() != 1 {
                    continue;
                }
                if expression
                    .slot_ref
                    .is_some_and(|slot| is_equal(destinations[0], slot, true))
                {
                    num_assignments += 1;
                }
            }
        }
        skip_expression = num_assignments > 2;
    }

    if expression.needs_validation && !skip_expression && start.block_warp().is_conditional_warp() {
        // The special case has no operation in its true branch; be
        // conservative and skip expressions nested inside another one.
        let mut candidates = vec![start];
        candidates.extend(body.iter().copied());
        for b in candidates {
            let Some(warp) = b.block_warp() else {
                continue;
            };
            let true_target = match &*warp.borrow() {
                Node::ConditionalWarp(inner) => inner.true_target,
                _ => None,
            };
            let Some(true_target) = true_target else {
                continue;
            };
            let contents = true_target.block_contents();
            let is_special_shape = contents.len() == 1
                && contents[0].is_no_op()
                && true_target.is_block_and(|inner| inner.warp.is_unconditional_warp());
            if !is_special_shape {
                continue;
            }

            is_special = true;
            let other_start = b != start;
            let nested = index > 0
                && find_warps_to(before, b).iter().any(|warp| {
                    let previous = blocks[index - 1].block_warp();
                    previous != Some(*warp)
                });
            if other_start || nested {
                skip_expression = true;
                break;
            }
        }
    }

    if !skip_expression {
        // Anything else jumping into the body is taken care of later.
        skip_expression = body.iter().any(|b| !find_warps_to(before, *b).is_empty());
    }

    (skip_expression, is_special)
}

fn eliminate_body_temporaries<'a>(alloc: &'a Allocator, body: &[ArenaNode<'a>]) -> Result<()> {
    // There may still be registers to eliminate before the body goes away,
    // which is why a temporary block stands in for it.
    let first = *body.first().expect("body length > 1");
    let last = *body.last().expect("body length > 1");
    let first_address = match &*first.borrow() {
        Node::Block(inner) => inner.first_address,
        _ => 0,
    };
    let last_address = match &*last.borrow() {
        Node::Block(inner) => inner.last_address,
        _ => 0,
    };
    let temporary = ArenaNode::new_block(
        alloc,
        Block {
            index: first.block_index(),
            first_address,
            last_address,
            last_body_address: 0,
            warpins_count: first.block_warpins(),
            is_loop: false,
            uclo_closes: ArenaVec::new_in(&alloc),
            contents: ArenaVec::from_iter_in([], &alloc),
            warp: last.block_warp(),
            meta: Meta::default(),
        },
    );

    let mut contents = Vec::new();
    for b in body {
        contents.extend(b.block_contents());
    }
    temporary.borrow_mut().block_set_contents(contents);

    slotworks::eliminate_temporary(
        alloc,
        temporary,
        slotworks::Options {
            ignore_ambiguous: false,
            ..Default::default()
        },
    )
}

fn merge_or_simplify_expression_blocks<'a>(
    alloc: &'a Allocator,
    blocks: &mut Vec<ArenaNode<'a>>,
    start_index: usize,
    start: ArenaNode<'a>,
    end: ArenaNode<'a>,
    single_incoming_warp: bool,
    replacements: &mut ReplacementMap<'a>,
) -> Result<()> {
    if single_incoming_warp {
        // Nothing but the start reaches the end, so the two can be merged.
        let mut contents = start.block_contents();
        contents.extend(end.block_contents());
        end.borrow_mut().block_set_contents(contents);
        start.borrow_mut().block_clear();

        blocks.remove(start_index);
        replace_targets(blocks, start, end, false);
        replacements.record(start, end);

        slotworks::eliminate_temporary(
            alloc,
            end,
            slotworks::Options {
                ignore_ambiguous: false,
                ..Default::default()
            },
        )?;
    } else {
        slotworks::eliminate_temporary(
            alloc,
            start,
            slotworks::Options {
                ignore_ambiguous: false,
                ..Default::default()
            },
        )?;
    }
    slotworks::simplify_ast(end, &mut |node| {
        let _ = slotworks::eliminate_temporary(alloc, node, slotworks::Options::default());
    });
    Ok(())
}

/// Whether the statement a special case produced really is the expression.
fn special_case_is_equivalent(statement: ArenaNode<'_>) -> bool {
    let borrowed = statement.borrow();
    let Node::Assignment(inner) = &*borrowed else {
        return false;
    };

    let destinations = inner.destinations.list_contents();
    let expressions = inner.expressions.list_contents();
    if destinations.len() != 1 || expressions.len() != 1 {
        return false;
    }

    let destination = destinations[0];
    let value = expressions[0];
    let value = match &*value.borrow() {
        Node::BinaryOperator(inner) => inner.right,
        _ => value,
    };

    is_equal(value, destination, true) || value.is_primitive_false()
}

// MARK: logical expression matcher

/// A piece of an expression being assembled: a value, the operator that joins
/// it to the next piece, or a group of pieces that has to be assembled first.
#[derive(Clone)]
enum Part<'a> {
    Node(ArenaNode<'a>),
    Operator(BinaryOperatorKind),
    Group(Vec<Part<'a>>),
}

/// How tightly the operators of a logical expression bind.
///
/// `or` binds looser than `and`, which is what makes the pieces of an
/// expression group the way they do.
fn operator_rank(kind: BinaryOperatorKind) -> i32 {
    match kind {
        BinaryOperatorKind::LogicalOr => 0,
        BinaryOperatorKind::LogicalAnd => 10,
        _ => 100,
    }
}

/// Builds the expression that assigns its value to the register the region
/// writes into.
fn unwarp_logical_expression<'a>(
    alloc: &'a Allocator,
    start: ArenaNode<'a>,
    end: ArenaNode<'a>,
    body: &[ArenaNode<'a>],
) -> Result<()> {
    let slot = find_expression_slot(body)
        .ok_or_else(|| internal("an expression without a value to assign"))?;

    let (true_terminator, false_terminator, body) = get_terminators(body);

    let mut parts = vec![start];
    parts.extend(body);
    let expression =
        compile_expression(alloc, &parts, Some(end), true_terminator, false_terminator)?;

    let destination = slot.deep_clone(alloc);
    let assignment = ArenaNode::new_assignment(
        alloc,
        Assignment {
            expressions: ArenaNode::new_expressions(alloc, vec![expression]),
            destinations: ArenaNode::new_variables(alloc, vec![destination]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        },
    );

    start.borrow_mut().block_push(assignment);
    Ok(())
}

/// The register the expression's value is written into.
fn find_expression_slot<'a>(body: &[ArenaNode<'a>]) -> Option<ArenaNode<'a>> {
    for block in body.iter().rev() {
        let Some(last) = block.block_last() else {
            continue;
        };
        return match &*last.borrow() {
            Node::Assignment(inner) => inner.destinations.list_first(),
            _ => None,
        };
    }
    None
}

/// Turns a region into an expression.
///
/// `true_end` and `false_end` are the terminators the expression can leave
/// through; `end` is the block the whole region ends at, when it is known.
pub(super) fn compile_expression<'a>(
    alloc: &'a Allocator,
    body: &[ArenaNode<'a>],
    end: Option<ArenaNode<'a>>,
    true_end: Option<ArenaNode<'a>>,
    false_end: Option<ArenaNode<'a>>,
) -> Result<ArenaNode<'a>> {
    let parts = unwarp_expression(alloc, body, end, true_end, false_end)?;

    if parts.len() < 3 {
        if parts.len() != 1 {
            return Err(internal("a logical expression without a value"));
        }
        return match &parts[0] {
            Part::Node(node) => Ok(*node),
            _ => Err(internal("a logical expression without a value")),
        };
    }

    let explicit = make_explicit_subexpressions(&parts);
    let expression = assemble_expression(alloc, &explicit)?;
    Ok(optimize_expression(alloc, expression))
}

// MARK: folding expressions

/// Rearranges an expression so the writer does not need brackets.
///
/// `1 + (2 + 3)` and `(1 + 2) + 3` mean the same thing for a commutative
/// operator, and the second one is written without brackets.
fn optimize_expression<'a>(alloc: &'a Allocator, expression: ArenaNode<'a>) -> ArenaNode<'a> {
    optimize_expression_skipping(alloc, expression, None)
}

fn optimize_expression_skipping<'a>(
    alloc: &'a Allocator,
    expression: ArenaNode<'a>,
    skip: Option<BinaryOperatorKind>,
) -> ArenaNode<'a> {
    let (kind, left, right) = match &*expression.borrow() {
        Node::BinaryOperator(inner) => (inner.kind, inner.left, inner.right),
        _ => return expression,
    };

    let left = optimize_expression_skipping(alloc, left, Some(kind));
    let right = optimize_expression_skipping(alloc, right, Some(kind));
    set_operator_operands(expression, left, right);

    // A node that is already being reorganized keeps its shape.
    if skip == Some(kind) {
        return expression;
    }
    if !kind.is_commutative() || kind.is_right_associative() {
        return expression;
    }
    // `==` and `~=` are commutative but swapping them would change which value
    // is returned.
    if matches!(
        kind,
        BinaryOperatorKind::Equal | BinaryOperatorKind::NotEqual
    ) {
        return expression;
    }

    let mut children = find_binary_operator_children(expression, kind);
    let mut result = children.remove(0);
    for child in children {
        let next = ArenaNode::new_binary(
            alloc,
            BinaryOperator {
                kind,
                left: result,
                right: child,
                meta: Meta::default(),
            },
        );
        result = next;
    }
    result
}

/// The operands of a chain of the same operator.
fn find_binary_operator_children<'a>(
    expression: ArenaNode<'a>,
    kind: BinaryOperatorKind,
) -> Vec<ArenaNode<'a>> {
    let (this_kind, left, right) = match &*expression.borrow() {
        Node::BinaryOperator(inner) => (inner.kind, inner.left, inner.right),
        _ => return vec![expression],
    };

    if this_kind != kind {
        return vec![expression];
    }

    let mut children = find_binary_operator_children(left, kind);
    children.extend(find_binary_operator_children(right, kind));
    children
}

fn set_operator_operands<'a>(expression: ArenaNode<'a>, left: ArenaNode<'a>, right: ArenaNode<'a>) {
    if let Node::BinaryOperator(inner) = &mut *expression.borrow_mut() {
        inner.left = left;
        inner.right = right;
    }
}

// MARK: unwarping expressions

/// The greedy matcher that turns a region into a flat list of values and
/// operators.
fn unwarp_expression<'a>(
    alloc: &'a Allocator,
    body: &[ArenaNode<'a>],
    end: Option<ArenaNode<'a>>,
    true_end: Option<ArenaNode<'a>>,
    false_end: Option<ArenaNode<'a>>,
) -> Result<Vec<Part<'a>>> {
    let mut parts: Vec<Part<'a>> = Vec::new();

    let terminator_index = match true_end {
        Some(true_end) => {
            let false_end = false_end.ok_or_else(|| internal("a terminator without its pair"))?;
            let mut index = true_end.block_index().min(false_end.block_index());
            if let Some(end) = end {
                index = index.min(end.block_index());
            }
            index
        }
        None => (end.ok_or_else(|| internal("an expression without a terminator"))?).block_index(),
    };

    let mut subexpression_start = 0usize;
    let mut i = 0usize;

    while i + 1 < body.len() {
        let Some(subexpression) = select_subexpression(
            body,
            i,
            subexpression_start,
            terminator_index,
            true_end,
            end,
        )?
        else {
            i += 1;
            continue;
        };

        let last_block = *subexpression
            .last()
            .ok_or_else(|| internal("an empty subexpression"))?;
        let last_block_index = body
            .iter()
            .position(|item| *item == last_block)
            .ok_or_else(|| internal("a subexpression ends outside its body"))?;
        let next_block = *body
            .get(last_block_index + 1)
            .ok_or_else(|| internal("a subexpression has no following block"))?;

        let operator = get_operator(&subexpression, subexpression.len() - 1, true_end, end)?;
        let new_subexpression = compile_subexpression(
            alloc,
            &subexpression,
            operator,
            last_block,
            next_block,
            true_end,
            end,
        )?;

        // A no-op has no value of its own, so it contributes nothing.
        if !new_subexpression.is_no_op() {
            parts.push(Part::Node(new_subexpression));
            parts.push(Part::Operator(operator));
        }

        i = last_block_index + 1;
        subexpression_start = i;
    }

    let last = *body
        .last()
        .ok_or_else(|| internal("an empty expression body"))?;
    let trailing = resolve_trailing_part(alloc, last, true_end, false_end, end)?;
    parts.push(Part::Node(trailing));

    Ok(parts)
}

fn select_subexpression<'a>(
    body: &[ArenaNode<'a>],
    mut i: usize,
    subexpression_start: usize,
    terminator_index: u32,
    true_end: Option<ArenaNode<'a>>,
    end: Option<ArenaNode<'a>>,
) -> Result<Option<Vec<ArenaNode<'a>>>> {
    let block = body[i];
    let warp = block
        .block_warp()
        .ok_or_else(|| internal("a block without a warp in an expression"))?;
    let target = warp
        .warp_target()
        .ok_or_else(|| internal("a warp without a target in an expression"))?;

    if target.block_index() < terminator_index {
        // A subexpression that starts before the end of this one, as in
        // `(foo and (bar and y or z)) or x`.
        if i != subexpression_start {
            return Ok(None);
        }

        let target_index = body
            .iter()
            .position(|item| *item == target)
            .ok_or_else(|| internal("a subexpression target is not in the body"))?;
        if target_index == 0 {
            return Ok(None);
        }
        let last_block = body[target_index - 1];
        let last_block_warp = last_block
            .block_warp()
            .ok_or_else(|| internal("a block without a warp in an expression"))?;
        let last_block_target = last_block_warp
            .warp_target()
            .ok_or_else(|| internal("a warp without a target in an expression"))?;

        if last_block_target.block_index() < terminator_index {
            return Ok(None);
        }

        return Ok(Some(body[i..target_index].to_vec()));
    }

    // Take every following block that leaves through the same
    // terminator with the same inversion.
    let mut warp = warp;
    while i + 2 < body.len() {
        let next_block = body[i + 1];
        let Some(next_warp) = next_block.block_warp() else {
            break;
        };
        if next_warp.warp_target() != Some(target) {
            break;
        }

        let next_inverted = is_inverted(&next_warp.borrow(), true_end, end);
        let this_inverted = if block.contains_primitive_condition() {
            !is_inverted(&warp.borrow(), true_end, end)
        } else {
            is_inverted(&warp.borrow(), true_end, end)
        };
        if next_inverted != this_inverted {
            break;
        }

        warp = next_warp;
        i += 1;
    }

    Ok(Some(body[subexpression_start..=i].to_vec()))
}

fn resolve_trailing_part<'a>(
    alloc: &'a Allocator,
    last: ArenaNode<'a>,
    true_end: Option<ArenaNode<'a>>,
    false_end: Option<ArenaNode<'a>>,
    end: Option<ArenaNode<'a>>,
) -> Result<ArenaNode<'a>> {
    let last_warp = last.block_warp();
    if last_warp.is_conditional_warp() {
        let warp = last_warp.expect("checked above");
        let (condition, inverted) = {
            let borrowed = warp.borrow();
            let Node::ConditionalWarp(inner) = &*borrowed else {
                unreachable!()
            };
            (inner.condition, is_inverted(&borrowed, true_end, end))
        };
        let condition = condition.ok_or_else(|| internal("a branch without a condition"))?;
        return if inverted {
            invert(alloc, condition)
        } else {
            Ok(condition)
        };
    }

    if let Some(source) = last.last_assignment_source() {
        return Ok(source);
    }

    // `A = B and A` leaves a no-op branch behind; the destination of the
    // branch that cannot be reached is the value.
    let mut special = None;
    let contents = last.block_contents();
    if contents.len() == 1 && contents[0].is_no_op() {
        let true_end =
            true_end.ok_or_else(|| internal("an expression without a true terminator"))?;
        let false_end =
            false_end.ok_or_else(|| internal("an expression without a false terminator"))?;

        if false_end.block_warpins() == 0 && true_end.block_contents().len() == 1 {
            special = Some(false_end);
        } else if true_end.block_warpins() == 0 && false_end.block_contents().len() == 1 {
            special = Some(true_end);
        }
    }

    if let Some(block) = special.filter(|block| !block.block_contents().is_empty()) {
        let contents = block.block_contents();
        return match &*contents[contents.len() - 1].borrow() {
            Node::Assignment(inner) => inner
                .destinations
                .list_first()
                .ok_or_else(|| internal("an assignment without a value")),
            _ => Err(internal("a branch without a value")),
        };
    }

    // The value is whichever constant the branch tests for.
    let goes_to_true =
        true_end.is_some() && last_warp.and_then(|warp| warp.warp_target()) == true_end;
    Ok(ArenaNode::new_primitive(
        alloc,
        if goes_to_true {
            PrimitiveKind::True
        } else {
            PrimitiveKind::False
        },
    ))
}

// MARK: operators

/// The operator that joins a subexpression to the one after it.
fn get_operator<'a>(
    blocks: &[ArenaNode<'a>],
    index: usize,
    true_end: Option<ArenaNode<'a>>,
    end: Option<ArenaNode<'a>>,
) -> Result<BinaryOperatorKind> {
    let block = blocks[index];
    let warp = block
        .block_warp()
        .ok_or_else(|| internal("a block without a warp in an expression"))?;

    if warp.is_unconditional_warp() {
        let source = block.last_assignment_source();

        let is_true = match source {
            Some(source) => source.is_unconditional_operator_true(),
            None => {
                // A chain of constant branches: the operator is the one the
                // constants before this block imply.
                let mut operator_source = None;
                let mut operator_index = index;
                while operator_index > 0 {
                    operator_index -= 1;
                    let preceding = blocks[operator_index];
                    let Some(preceding_warp) = preceding.block_warp() else {
                        break;
                    };
                    if !preceding_warp.is_unconditional_warp() {
                        break;
                    }

                    match preceding.last_assignment_source() {
                        Some(preceding_source)
                            if preceding_source.is_primitive()
                                || preceding_source.is_binary_operator() =>
                        {
                            operator_source = Some(preceding_source);
                        }
                        _ => break,
                    }
                }

                match operator_source {
                    Some(source) => source.is_unconditional_operator_true(),
                    None => {
                        let target = warp.warp_target();
                        true_end.is_some() && target == true_end
                    }
                }
            }
        };

        Ok(if is_true {
            BinaryOperatorKind::LogicalOr
        } else {
            BinaryOperatorKind::LogicalAnd
        })
    } else {
        Ok(if is_inverted(&warp.borrow(), true_end, end) {
            BinaryOperatorKind::LogicalOr
        } else {
            BinaryOperatorKind::LogicalAnd
        })
    }
}

impl<'a> ArenaNode<'a> {
    /// Whether the value this node produces is true.
    ///
    /// A constant or a computed value counts as true; only a constant `false`,
    /// or a logical operator that can produce one, does not.
    fn is_unconditional_operator_true(self) -> bool {
        match &*self.borrow() {
            Node::Constant(_) | Node::UnaryOperator(_) => true,
            Node::BinaryOperator(inner) => {
                let (kind, left, right) = (inner.kind, inner.left, inner.right);
                let is_logical = matches!(
                    kind,
                    BinaryOperatorKind::LogicalOr | BinaryOperatorKind::LogicalAnd
                );
                if !is_logical {
                    return true;
                }

                match (primitive_operand(left), primitive_operand(right)) {
                    (Some(left), Some(right)) => {
                        if left == PrimitiveKind::False {
                            if right == PrimitiveKind::False {
                                false
                            } else {
                                kind == BinaryOperatorKind::LogicalOr
                            }
                        } else {
                            right == PrimitiveKind::False && kind == BinaryOperatorKind::LogicalOr
                        }
                    }
                    _ => true,
                }
            }
            Node::Primitive(primitive) => primitive.kind == PrimitiveKind::True,
            _ => true,
        }
    }
}

/// Evaluates an operand to a boolean primitive kind when it is constant or a logical operator.
fn primitive_operand(operand: ArenaNode<'_>) -> Option<PrimitiveKind> {
    match &*operand.borrow() {
        Node::BinaryOperator(_) => Some(if operand.is_unconditional_operator_true() {
            PrimitiveKind::True
        } else {
            PrimitiveKind::False
        }),
        Node::Primitive(primitive) => Some(primitive.kind),
        _ => None,
    }
}

impl<'a> ArenaNode<'a> {
    /// The value the last statement of this block computes, if it has one.
    fn last_assignment_source(self) -> Option<ArenaNode<'a>> {
        let last = self.block_last()?;

        match &*last.borrow() {
            Node::Assignment(inner) => inner.expressions.list_first(),
            Node::Return(inner) => inner.returns.list_first(),
            Node::FunctionCall(_) | Node::NoOp(_) => None,
            _ => None,
        }
    }
}

/// Takes the value out of a block that only holds it to pass it on.
fn take_last_assignment_source<'a>(block: ArenaNode<'a>) -> Option<ArenaNode<'a>> {
    let last = block.borrow_mut().block_pop()?;

    match &*last.borrow() {
        Node::Assignment(inner) => inner.expressions.list_first(),
        _ => Some(last),
    }
}

// MARK: result assembly

/// Builds the expression of one subexpression.
fn compile_subexpression<'a>(
    alloc: &'a Allocator,
    subexpression: &[ArenaNode<'a>],
    operator: BinaryOperatorKind,
    block: ArenaNode<'a>,
    next_block: ArenaNode<'a>,
    true_end: Option<ArenaNode<'a>>,
    end: Option<ArenaNode<'a>>,
) -> Result<ArenaNode<'a>> {
    let warp = block
        .block_warp()
        .ok_or_else(|| internal("a block without a warp in an expression"))?;

    if subexpression.len() == 1 {
        if warp.is_unconditional_warp() {
            return take_last_assignment_source(block)
                .ok_or_else(|| internal("a block without a value in an expression"));
        }

        let (condition, inverted) = {
            let borrowed = warp.borrow();
            let Node::ConditionalWarp(inner) = &*borrowed else {
                return Err(internal("a block without a condition"));
            };
            (inner.condition, is_inverted(&borrowed, true_end, end))
        };
        let condition = condition.ok_or_else(|| internal("a branch without a condition"))?;
        return if inverted {
            invert(alloc, condition)
        } else {
            Ok(condition)
        };
    }

    let (sub_true, sub_false) = if warp.is_unconditional_warp() {
        let target = warp
            .warp_target()
            .ok_or_else(|| internal("a warp without a target in an expression"))?;
        if operator == BinaryOperatorKind::LogicalOr {
            (target, next_block)
        } else {
            (next_block, target)
        }
    } else {
        let (true_target, false_target) = {
            let borrowed = warp.borrow();
            let Node::ConditionalWarp(inner) = &*borrowed else {
                return Err(internal("a block without a condition"));
            };
            (inner.true_target, inner.false_target)
        };
        let true_target = true_target.ok_or_else(|| internal("a branch without a target"))?;
        let false_target = false_target.ok_or_else(|| internal("a branch without a target"))?;

        if operator == BinaryOperatorKind::LogicalOr {
            (false_target, true_target)
        } else {
            (true_target, false_target)
        }
    };

    compile_expression(alloc, subexpression, None, Some(sub_true), Some(sub_false))
}

/// Whether a branch tests the opposite of what its condition says.
fn is_inverted<'a>(
    warp: &Node<'a>,
    true_end: Option<ArenaNode<'a>>,
    end: Option<ArenaNode<'a>>,
) -> bool {
    match warp {
        Node::UnconditionalWarp(inner) => match (inner.target, end) {
            (Some(target), Some(end)) => target == end,
            _ => false,
        },
        Node::ConditionalWarp(inner) => {
            if inner
                .false_target
                .zip(true_end)
                .is_some_and(|(a, b)| a == b)
            {
                return true;
            }

            let goes_to_end = match (inner.false_target, end) {
                (Some(target), Some(end)) => target == end,
                _ => false,
            };
            if !goes_to_end {
                return false;
            }

            // A branch that leaves at the end is inverted when its condition is
            // a negation.
            match &inner.condition {
                Some(condition) => match &*condition.borrow() {
                    Node::BinaryOperator(_) => false,
                    Node::UnaryOperator(unary) => unary.kind == UnaryOperatorKind::Not,
                    _ => false,
                },
                None => false,
            }
        }
        _ => false,
    }
}

/// The opposite of a condition.
pub(super) fn invert<'a>(alloc: &'a Allocator, expression: ArenaNode<'a>) -> Result<ArenaNode<'a>> {
    let borrowed = expression.borrow();
    match &*borrowed {
        Node::UnaryOperator(inner) if inner.kind == UnaryOperatorKind::Not => Ok(inner.operand),
        Node::BinaryOperator(inner) => {
            let (kind, left, right, meta) = (inner.kind, inner.left, inner.right, inner.meta);
            drop(borrowed);

            let negated = match kind {
                BinaryOperatorKind::LessThan => Some(BinaryOperatorKind::GreaterOrEqual),
                BinaryOperatorKind::GreaterThan => Some(BinaryOperatorKind::LessOrEqual),
                BinaryOperatorKind::LessOrEqual => Some(BinaryOperatorKind::GreaterThan),
                BinaryOperatorKind::GreaterOrEqual => Some(BinaryOperatorKind::LessThan),
                BinaryOperatorKind::NotEqual => Some(BinaryOperatorKind::Equal),
                BinaryOperatorKind::Equal => Some(BinaryOperatorKind::NotEqual),
                BinaryOperatorKind::LogicalOr => Some(BinaryOperatorKind::LogicalAnd),
                BinaryOperatorKind::LogicalAnd => Some(BinaryOperatorKind::LogicalOr),
                _ => None,
            };

            let Some(negated) = negated else {
                return Err(Error::Unsupported(format!(
                    "cannot invert a `{}` expression",
                    kind.as_str()
                )));
            };

            let (left, right) = if matches!(
                negated,
                BinaryOperatorKind::LogicalOr | BinaryOperatorKind::LogicalAnd
            ) {
                (invert(alloc, left)?, invert(alloc, right)?)
            } else {
                // The original has to stay where it is, so the negation is
                // built from copies.
                (left.deep_clone(alloc), right.deep_clone(alloc))
            };

            Ok(ArenaNode::new_binary(
                alloc,
                BinaryOperator {
                    kind: negated,
                    left,
                    right,
                    meta,
                },
            ))
        }
        _ => Ok(ArenaNode::new_unary(
            alloc,
            UnaryOperator {
                kind: UnaryOperatorKind::Not,
                operand: expression,
                meta: Meta::default(),
            },
        )),
    }
}

/// Joins the parts of an expression into a tree.
fn assemble_expression<'a>(alloc: &'a Allocator, parts: &[Part<'a>]) -> Result<ArenaNode<'a>> {
    if parts.len() == 1 {
        return assemble_part(alloc, &parts[0]);
    }
    if parts.len() < 3 {
        return Err(internal("a logical expression with a missing operand"));
    }

    let mut result = ArenaNode::new_binary(
        alloc,
        BinaryOperator {
            kind: operator_of(&parts[parts.len() - 2])?,
            left: assemble_part(alloc, &parts[parts.len() - 3])?,
            right: assemble_part(alloc, &parts[parts.len() - 1])?,
            meta: Meta::default(),
        },
    );

    let mut i = parts.len() - 3;
    while i >= 2 {
        let operator = operator_of(&parts[i - 1])?;
        let component = assemble_part(alloc, &parts[i - 2])?;

        result = ArenaNode::new_binary(
            alloc,
            BinaryOperator {
                kind: operator,
                left: component,
                right: result,
                meta: Meta::default(),
            },
        );

        i -= 2;
    }

    Ok(result)
}

fn assemble_part<'a>(alloc: &'a Allocator, part: &Part<'a>) -> Result<ArenaNode<'a>> {
    match part {
        Part::Node(node) => Ok(*node),
        Part::Group(items) => assemble_expression(alloc, items),
        Part::Operator(_) => Err(internal("an operator where a value was expected")),
    }
}

fn operator_of(part: &Part<'_>) -> Result<BinaryOperatorKind> {
    match part {
        Part::Operator(kind) => Ok(*kind),
        _ => Err(internal("a value where an operator was expected")),
    }
}

/// Splits the topmost expression at every change of operator.
///
/// The assembly phase needs to know where a subexpression starts and ends,
/// which is what the grouping makes explicit.
fn make_explicit_subexpressions<'a>(parts: &[Part<'a>]) -> Vec<Part<'a>> {
    let mut patched: Vec<Part<'a>> = Vec::new();
    let mut i = 0usize;

    let mut last_operator = operator_of(&parts[1]).unwrap_or(BinaryOperatorKind::LogicalOr);
    let mut subexpression_start: Option<usize> = None;

    while i + 1 < parts.len() {
        let component = parts[i].clone();
        let operator = match operator_of(&parts[i + 1]) {
            Ok(operator) => operator,
            Err(_) => break,
        };

        if operator_rank(operator) < operator_rank(last_operator) {
            subexpression_start = Some(i);
            last_operator = operator;
        } else if let Some(start) = subexpression_start.filter(|&start| start > 0) {
            if operator_rank(operator) > operator_rank(last_operator) && (i - start) % 2 != 0 {
                patched.push(Part::Group(parts[start..i].to_vec()));
                subexpression_start = None;
            }
        } else {
            patched.push(component);
            patched.push(Part::Operator(operator));
        }

        i += 2;
    }

    if let Some(start) = subexpression_start {
        patched.push(Part::Group(parts[start..].to_vec()));
    } else if let Some(last) = parts.last() {
        patched.push(last.clone());
    }

    patched
}
