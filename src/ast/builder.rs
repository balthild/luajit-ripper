//! Builds an AST with a control flow graph from a prototype.
//!
//! This is a port of ljd's `ast/builder.py`. The instructions of a prototype
//! are split into basic blocks that end in a "warp" (a branch, a loop head or a
//! fallthrough), and every remaining instruction becomes a statement.
//!
//! Three repair passes run first, because LuaJIT's code generator produces a
//! few instruction sequences that would otherwise be misread: inverted
//! comparisons, `repeat until true` loops and a broken form of unary
//! expression assignment.

use std::collections::HashMap;

use oxc_allocator::{Allocator, ArenaVec};

use super::ext::*;
use super::nodes::*;
use crate::bytecode::constants::NumConst;
use crate::bytecode::debuginfo::{DebugInfo, VariableInfo};
use crate::bytecode::opcodes::{Mode, Opcode};
use crate::bytecode::{Chunk, Const, ConstKey, Ins, Prototype, SLOT_TRUE};
use crate::error::{Error, Result};

// MARK: instruction tables

/// Instructions that end a block and encode a jump target.
const JUMP_WARP_INSTRUCTIONS: [Opcode; 5] = [
    Opcode::UCLO,
    Opcode::ISNEXT,
    Opcode::JMP,
    Opcode::FORI,
    Opcode::JFORI,
];

/// Instructions that end a block.
const WARP_INSTRUCTIONS: [Opcode; 12] = [
    Opcode::UCLO,
    Opcode::ISNEXT,
    Opcode::JMP,
    Opcode::FORI,
    Opcode::JFORI,
    Opcode::FORL,
    Opcode::IFORL,
    Opcode::JFORL,
    Opcode::ITERL,
    Opcode::IITERL,
    Opcode::JITERL,
    Opcode::LOOP,
];

// MARK: warp predicates

fn is_jump_warp(op: Opcode) -> bool {
    JUMP_WARP_INSTRUCTIONS.contains(&op)
}

fn is_warp(op: Opcode) -> bool {
    WARP_INSTRUCTIONS.contains(&op)
}

// MARK: builder

/// Mutable state of one prototype while it is being built.
struct Builder<'a> {
    /// The arena every node of this function goes into.
    alloc: &'a Allocator,
    chunk: &'a Chunk<'a>,
    prototype: &'a Prototype<'a>,
    /// Instructions of the prototype; the repair passes insert into this copy.
    instructions: Vec<Ins>,
    /// Source line for every instruction address; mutated by the repair passes.
    line_map: Vec<u32>,
    /// Local variable info; mutated by the repair passes.
    variables: Vec<VariableInfo<'a>>,
    debug_modified: bool,
    blocks: Vec<ArenaNode<'a>>,
    block_starts: HashMap<u32, ArenaNode<'a>>,
    /// Number of trailing instructions consumed by the warp that was just
    /// built.
    warp_shift: u32,
}

/// Builds the AST of the root prototype of a chunk into `alloc`.
pub fn build<'a>(alloc: &'a Allocator, chunk: &'a Chunk<'a>) -> Result<ArenaNode<'a>> {
    build_function(alloc, chunk, chunk.root)
}

/// Builds the AST of a single prototype.
pub fn build_function<'a>(
    alloc: &'a Allocator,
    chunk: &'a Chunk<'a>,
    prototype: &'a Prototype<'a>,
) -> Result<ArenaNode<'a>> {
    let mut builder = Builder {
        alloc,
        chunk,
        prototype,
        instructions: prototype.instructions.to_vec(),
        line_map: prototype.debug.addr_to_line.to_vec(),
        variables: prototype.debug.variable_info.to_vec(),
        debug_modified: false,
        blocks: Vec::new(),
        block_starts: HashMap::new(),
        warp_shift: 0,
    };

    builder.build_function_definition(prototype)
}

impl<'a> Builder<'a> {
    // MARK: entry points

    fn build_function_definition(&mut self, prototype: &Prototype<'a>) -> Result<ArenaNode<'a>> {
        let mut arguments = Vec::new();
        for slot in 0..u32::from(prototype.num_params) {
            arguments.push(self.build_slot(0, slot));
        }
        if prototype.flags.is_variadic() {
            arguments.push(ArenaNode::new(self.alloc, Node::Vararg));
        }

        let statements = self.build_function_blocks()?;
        let arguments = ArenaNode::new_identifiers(self.alloc, arguments);
        let debug = if self.debug_modified && !prototype.debug.is_empty() {
            self.alloc.alloc(DebugInfo {
                addr_to_line: ArenaVec::from_iter_in(self.line_map.iter().copied(), &self.alloc),
                upvalue_names: ArenaVec::from_iter_in(
                    prototype.debug.upvalue_names.iter().copied(),
                    &self.alloc,
                ),
                variable_info: ArenaVec::from_iter_in(self.variables.iter().copied(), &self.alloc),
            })
        } else {
            prototype.debug
        };
        let definition = FunctionDefinition {
            arguments,
            statements,
            upvalues: ArenaVec::from_iter_in(
                prototype.constants.upvalue_refs.iter().copied(),
                &self.alloc,
            ),
            debug,
            instruction_count: self.instructions.len(),
            meta: Meta::default(),
        };

        Ok(ArenaNode::new_function_definition(self.alloc, definition))
    }

    fn build_function_blocks(&mut self) -> Result<ArenaNode<'a>> {
        self.split_blocks()?;
        self.establish_warps()?;

        self.set_warpins_count(0, 1);

        let blocks = self.blocks.clone();
        let mut previous: Option<ArenaNode> = None;

        for block in blocks {
            let (first, last, last_body) = self.block_addresses(block);
            self.fill_block(block, first, last, last_body)?;

            // A block that is empty, jumps away and directly follows a
            // conditional branch is an empty `then` body.
            let empty_jump_block =
                block.is_block_and(|block| block.contents.is_empty() && block.warp.is_jump());
            let previous_is_conditional =
                previous.is_block_and(|block| block.warp.is_conditional_warp());

            if empty_jump_block && previous_is_conditional {
                self.create_no_op(first, block);
            }

            previous = Some(block);
        }

        Ok(ArenaNode::new_statements(
            self.alloc,
            self.blocks.iter().copied(),
        ))
    }

    /// Turns the instructions of a block into statements.
    fn fill_block(
        &mut self,
        block: ArenaNode<'a>,
        first: u32,
        last: u32,
        last_body: u32,
    ) -> Result<()> {
        for addr in first..=last {
            let instruction = self.instruction_at(addr as usize)?;

            // Loop markers are searched up to `last`, not `last_body`,
            // otherwise a trailing `FORI` would be missed.
            let is_loop_marker = (Opcode::LOOP..=Opcode::JLOOP).contains(&instruction.op)
                || (Opcode::FORI..=Opcode::JFORI).contains(&instruction.op);
            if is_loop_marker {
                self.mark_loop(block);
            }

            if addr > last_body {
                continue;
            }

            // A `UCLO` inside the block closes registers without leaving a
            // statement behind; recording where lets later passes tell a
            // reused register apart from one variable written twice.
            if instruction.op == Opcode::UCLO
                && let Node::Block(inner) = &mut *block.borrow_mut()
            {
                inner.uclo_closes.push((addr, instruction.a));
            }

            if let Some((statement, marked)) = self.build_statement(addr, instruction)? {
                let meta = Meta::new(addr, self.line_of(addr));
                for element in marked.iter().copied().chain(std::iter::once(statement)) {
                    element.borrow_mut().set_meta(meta);
                }
                if let Node::Block(inner) = &mut *block.borrow_mut() {
                    inner.contents.push(statement);
                }
            }
        }
        Ok(())
    }

    fn block_addresses(&self, block: ArenaNode<'a>) -> (u32, u32, u32) {
        match &*block.borrow() {
            Node::Block(block) => (
                block.first_address,
                block.last_address,
                block.last_body_address,
            ),
            _ => unreachable!("only blocks are expected here"),
        }
    }

    fn set_warpins_count(&self, index: usize, count: u32) {
        if let Some(node) = self.blocks.get(index)
            && let Node::Block(block) = &mut *node.borrow_mut()
        {
            block.warpins_count = count;
        }
    }

    fn mark_loop(&self, block: ArenaNode<'a>) {
        if let Node::Block(inner) = &mut *block.borrow_mut() {
            inner.is_loop = true;
        }
    }

    fn line_of(&self, addr: u32) -> u32 {
        self.line_map.get(addr as usize).copied().unwrap_or(0)
    }

    fn instruction_at(&self, addr: usize) -> Result<Ins> {
        self.instructions
            .get(addr)
            .copied()
            .ok_or_else(|| self.malformed(&format!("instruction {addr} is out of bounds")))
    }

    fn kgc(&self, index: u32) -> Result<&'a Const<'a>> {
        let prototype = self.prototype;
        prototype
            .constants
            .kgc_at(index)
            .ok_or_else(|| self.malformed(&format!("constant {index} does not exist")))
    }

    fn knum(&self, index: u32) -> Result<NumConst> {
        self.prototype
            .constants
            .knum_at(index)
            .ok_or_else(|| self.malformed(&format!("number constant {index} does not exist")))
    }

    fn malformed(&self, what: &str) -> Error {
        Error::DecompilationFailed {
            function: self.chunk.header.chunk_name().to_string(),
            reason: what.to_string(),
        }
    }

    // MARK: block splitting

    fn split_blocks(&mut self) -> Result<()> {
        self.fix_inverted_comparison_expressions();
        self.fix_broken_repeat_until_loops()?;
        self.fix_broken_unary_expressions()?;

        let mut last_addresses: Vec<u32> = Vec::new();
        let mut addr = 1u32;

        while (addr as usize) < self.instructions.len() {
            let instruction = self.instructions[addr as usize];
            if !is_warp(instruction.op) {
                addr += 1;
                continue;
            }

            if is_jump_warp(instruction.op) {
                let destination = self.jump_destination(addr, &instruction)?;
                // A `UCLO` that does not branch is not a block boundary.
                if instruction.op != Opcode::UCLO || destination != addr + 1 {
                    if destination == 0 {
                        return Err(self.malformed("jump to the function header"));
                    }
                    last_addresses.push(destination - 1);
                    last_addresses.push(addr);
                }
            } else {
                last_addresses.push(addr);
            }

            addr += 1;
        }

        last_addresses.sort_unstable();
        last_addresses.dedup();
        if self.instructions.len() <= 1 {
            return Err(self.malformed("function has no instructions"));
        }
        last_addresses.push(self.instructions.len() as u32 - 1);

        // A jump to address 0 would create a block holding only the function
        // header, which is never useful.
        if last_addresses.first() == Some(&0) {
            last_addresses.remove(0);
        }

        let mut previous_last_address = 0u32;
        for (index, last_address) in last_addresses.into_iter().enumerate() {
            let block = ArenaNode::new_block(
                self.alloc,
                Block::new(
                    self.alloc,
                    index as u32,
                    previous_last_address + 1,
                    last_address,
                ),
            );
            self.blocks.push(block);
            self.block_starts.insert(previous_last_address + 1, block);
            previous_last_address = last_address;
        }

        if self.blocks.is_empty() {
            return Err(self.malformed("function without blocks"));
        }

        Ok(())
    }

    fn establish_warps(&mut self) -> Result<()> {
        self.set_warpins_count(0, 1);

        // Building a warp may insert a placeholder block, so the loop has to
        // walk a snapshot of the block list rather than indices into it.
        let count = self.blocks.len();
        let blocks: Vec<ArenaNode<'a>> = self.blocks[..count.saturating_sub(1)].to_vec();
        for block in blocks {
            let (first, last, _) = self.block_addresses(block);

            let start_addr = std::cmp::max(last.saturating_sub(1), first);
            let end_addr = last + 1;
            let warp = self.build_warp(last, start_addr, end_addr)?;
            let shift = self.warp_shift;
            let last_body = last.saturating_sub(shift);

            if let Node::Block(inner) = &mut *block.borrow_mut() {
                inner.last_body_address = last_body;
                inner.warp = Some(warp);
            }
            warp.borrow_mut().set_meta(Meta::new(last_body + 1, 0));
        }

        let last_block = self
            .blocks
            .last()
            .copied()
            .ok_or_else(|| self.malformed("function without blocks"))?;
        let (_, last, _) = self.block_addresses(last_block);
        let end_warp = ArenaNode::new_end_warp(
            self.alloc,
            EndWarp {
                target: None,
                meta: Meta::new(last, 0),
            },
        );
        if let Node::Block(inner) = &mut *last_block.borrow_mut() {
            inner.last_body_address = last;
            inner.warp = Some(end_warp);
        }

        Ok(())
    }

    /// Builds the warp of the block that ends at `last_addr`, from the one or
    /// two instructions that end the block.
    fn build_warp(
        &mut self,
        last_addr: u32,
        start_addr: u32,
        end_addr: u32,
    ) -> Result<ArenaNode<'a>> {
        let last = self.instruction_at(last_addr as usize)?;
        let span = end_addr.saturating_sub(start_addr) as usize;

        if matches!(last.op, Opcode::JMP | Opcode::UCLO | Opcode::ISNEXT) {
            self.build_jump_warp(last_addr, span)
        } else if (Opcode::ITERL..=Opcode::JITERL).contains(&last.op) {
            if span != 2 {
                return Err(self.malformed("iterator loop warp without an iterator call"));
            }
            self.build_iterator_warp(last_addr)
        } else if (Opcode::FORL..=Opcode::JFORL).contains(&last.op) {
            self.build_numeric_loop_warp(last_addr, last)
        } else {
            self.build_flow_warp(last_addr, last)
        }
    }

    fn build_jump_warp(&mut self, last_addr: u32, span: usize) -> Result<ArenaNode<'a>> {
        let last = self.instruction_at(last_addr as usize)?;
        let previous = if span == 1 {
            None
        } else {
            let prev_addr = last_addr
                .checked_sub(1)
                .ok_or_else(|| self.malformed("jump warp at address 0"))?;
            Some(self.instruction_at(prev_addr as usize)?.op)
        };

        let is_conditional = previous.is_some_and(|op| (op as u32) <= Opcode::ISF as u32);
        if is_conditional {
            if last.op == Opcode::ISNEXT {
                return Err(self.malformed("ISNEXT used as a comparison"));
            }
            self.build_conditional_warp(last_addr)
        } else {
            self.build_unconditional_warp(last_addr, last)
        }
    }

    fn build_conditional_warp(&mut self, last_addr: u32) -> Result<ArenaNode<'a>> {
        let condition_addr = last_addr
            .checked_sub(1)
            .ok_or_else(|| self.malformed("conditional warp at address 0"))?;
        let condition = self.instruction_at(condition_addr as usize)?;
        let jump = self.instruction_at(last_addr as usize)?;

        let (expression, slot) = if matches!(condition.op, Opcode::ISTC | Opcode::ISFC) {
            (
                self.build_unary_expression(condition_addr, &condition)?,
                Some(condition.a),
            )
        } else if condition.op >= Opcode::IST {
            (
                self.build_unary_expression(condition_addr, &condition)?,
                Some(condition.cd),
            )
        } else {
            // A comparison keeps its result in no register at all.
            (
                self.build_comparison_expression(condition_addr, &condition)?,
                None,
            )
        };

        let destination = self.jump_destination(last_addr, &jump)?;
        let false_target = self.warp_in_block(destination)?;
        let original_true_target = self.warp_in_block(last_addr + 1)?;

        // A jump to the very next instruction means an empty `then` or `else`
        // body; a placeholder block keeps the shape of the graph intact.
        let true_target = if destination == last_addr + 1
            && !matches!(condition.op, Opcode::ISTC | Opcode::ISFC)
        {
            let block = ArenaNode::new_block(
                self.alloc,
                Block::new(
                    self.alloc,
                    original_true_target.block_index(),
                    last_addr + 1,
                    last_addr + 1,
                ),
            );
            let flow = ArenaNode::new_unconditional_warp(
                self.alloc,
                UnconditionalWarp {
                    kind: UnconditionalWarpKind::Flow,
                    target: Some(original_true_target),
                    uclo_base: None,
                    meta: Meta::new(last_addr, 0),
                },
            );
            if let Node::Block(inner) = &mut *block.borrow_mut() {
                inner.warpins_count = 1;
                // The placeholder holds no instructions of its own: its body
                // ends before it starts, exactly like an empty branch.
                inner.last_body_address = last_addr.saturating_sub(1);
                inner.warp = Some(flow);
            }

            let position = self
                .blocks
                .iter()
                .position(|candidate| *candidate == original_true_target)
                .ok_or_else(|| self.malformed("conditional target is not a block"))?;
            self.blocks.insert(position, block);
            self.create_no_op(last_addr, block);
            block
        } else {
            original_true_target
        };

        self.warp_shift = 2;
        Ok(ArenaNode::new_conditional_warp(
            self.alloc,
            ConditionalWarp {
                condition: Some(expression),
                true_target: Some(true_target),
                false_target: Some(false_target),
                slot,
                meta: Meta::default(),
            },
        ))
    }

    fn build_unconditional_warp(&mut self, addr: u32, instruction: Ins) -> Result<ArenaNode<'a>> {
        let is_uclo = instruction.op == Opcode::UCLO;
        if is_uclo && instruction.jump_offset() == 0 {
            return self.build_flow_warp(addr, instruction);
        }
        let destination = self.jump_destination(addr, &instruction)?;
        let target = self.warp_in_block(destination)?;

        self.warp_shift = 1;
        Ok(ArenaNode::new_unconditional_warp(
            self.alloc,
            UnconditionalWarp {
                kind: UnconditionalWarpKind::Jump,
                target: Some(target),
                uclo_base: is_uclo.then_some(instruction.a),
                // A warp is not a statement: giving it an address would move
                // the points where locals are named.
                meta: Meta::default(),
            },
        ))
    }

    fn build_iterator_warp(&mut self, last_addr: u32) -> Result<ArenaNode<'a>> {
        let iterator_addr = last_addr
            .checked_sub(1)
            .ok_or_else(|| self.malformed("iterator loop at address 0"))?;
        let iterator = self.instruction_at(iterator_addr as usize)?;
        if !matches!(iterator.op, Opcode::ITERC | Opcode::ITERN) {
            return Err(self.malformed("iterator loop without an iterator call"));
        }

        let base = iterator.a;
        let controls = ArenaNode::new_expressions(
            self.alloc,
            vec![
                self.build_slot(iterator_addr, base.wrapping_sub(3)),
                self.build_slot(iterator_addr, base.wrapping_sub(2)),
                self.build_slot(iterator_addr, base.wrapping_sub(1)),
            ],
        );

        let mut loop_variables = Vec::new();
        if let Some(count) = iterator.b.checked_sub(1) {
            for offset in 0..count {
                loop_variables
                    .push(self.build_slot(iterator_addr.saturating_sub(1), base + offset));
            }
        }

        let jump = self.instruction_at(last_addr as usize)?;
        let destination = self.jump_destination(last_addr, &jump)?;
        let way_out = self.warp_in_block(last_addr + 1)?;
        let body = self.warp_in_block(destination)?;

        self.warp_shift = 2;
        Ok(ArenaNode::new_iterator_warp(
            self.alloc,
            IteratorWarp {
                variables: ArenaNode::new_variables(self.alloc, loop_variables),
                controls,
                body: Some(body),
                way_out: Some(way_out),
                meta: Meta::default(),
            },
        ))
    }

    fn build_numeric_loop_warp(&mut self, addr: u32, instruction: Ins) -> Result<ArenaNode<'a>> {
        let base = instruction.a;
        let index = self.build_slot(addr, base + 3);
        let controls = ArenaNode::new_expressions(
            self.alloc,
            vec![
                self.build_slot(addr, base),
                self.build_slot(addr, base + 1),
                self.build_slot(addr, base + 2),
            ],
        );

        let destination = self.jump_destination(addr, &instruction)?;
        let body = self.warp_in_block(destination)?;
        let way_out = self.warp_in_block(addr + 1)?;

        self.warp_shift = 1;
        Ok(ArenaNode::new_numeric_loop_warp(
            self.alloc,
            NumericLoopWarp {
                index,
                controls,
                body: Some(body),
                way_out: Some(way_out),
                meta: Meta::default(),
            },
        ))
    }

    fn build_flow_warp(&mut self, addr: u32, instruction: Ins) -> Result<ArenaNode<'a>> {
        let target = self.warp_in_block(addr + 1)?;
        self.warp_shift = if matches!(instruction.op, Opcode::FORI | Opcode::UCLO) {
            1
        } else {
            0
        };
        // A non-branching `UCLO` still closes registers, so its base is kept
        // even though it is not a UCLO return.
        let uclo_base = (instruction.op == Opcode::UCLO).then_some(instruction.a);
        Ok(ArenaNode::new_unconditional_warp(
            self.alloc,
            UnconditionalWarp {
                kind: UnconditionalWarpKind::Flow,
                target: Some(target),
                uclo_base,
                // A warp is not a statement: giving it an address would move
                // the points where locals are named.
                meta: Meta::default(),
            },
        ))
    }

    fn warp_in_block(&mut self, addr: u32) -> Result<ArenaNode<'a>> {
        let block = self.block_starts.get(&addr).copied().ok_or_else(|| {
            self.malformed(&format!("branch target {addr} is not the start of a block"))
        })?;
        if let Node::Block(inner) = &mut *block.borrow_mut() {
            inner.warpins_count += 1;
        }
        Ok(block)
    }

    fn jump_destination(&self, addr: u32, instruction: &Ins) -> Result<u32> {
        let target = instruction.jump_target(addr);
        u32::try_from(target).map_err(|_| self.malformed("jump target is outside the function"))
    }

    fn create_no_op(&self, addr: u32, block: ArenaNode<'a>) {
        let statement = ArenaNode::new_noop(
            self.alloc,
            NoOp {
                is_placeholder: true,
                meta: Meta::new(addr, self.line_of(addr)),
            },
        );
        if let Node::Block(inner) = &mut *block.borrow_mut() {
            inner.contents.push(statement);
        }
    }

    // MARK: statements

    fn build_statement(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<Option<(ArenaNode<'a>, Vec<ArenaNode<'a>>)>> {
        if matches!(instruction.def().a, Mode::Dst | Mode::Uv) {
            return self.build_var_assignment(addr, instruction).map(Some);
        }

        match instruction.op {
            Opcode::KNIL => self.build_knil(addr, instruction).map(Some),
            Opcode::GSET => self.build_global_assignment(addr, instruction).map(Some),
            Opcode::TSETV | Opcode::TSETS | Opcode::TSETB | Opcode::TSETR => {
                self.build_table_assignment(addr, instruction).map(Some)
            }
            Opcode::TSETM => self
                .build_table_mass_assignment(addr, instruction)
                .map(Some),
            Opcode::CALLM | Opcode::CALL | Opcode::CALLMT | Opcode::CALLT => {
                self.build_call(addr, instruction)
            }
            Opcode::VARG => self.build_vararg(addr, instruction).map(Some),
            Opcode::RETM | Opcode::RET | Opcode::RET0 | Opcode::RET1 => {
                self.build_return(addr, instruction).map(Some)
            }
            // `UCLO` and the loop markers only produce warps.
            _ => Ok(None),
        }
    }

    fn build_var_assignment(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let op = instruction.op;

        let expression = if op.is_unary() {
            self.build_unary_expression(addr, &instruction)?
        } else if (Opcode::ADDVN..=Opcode::POW).contains(&op) {
            self.build_binary_expression(addr, &instruction)?
        } else if op.is_bitop() {
            self.build_bitop_expression(addr, &instruction)?
        } else if op == Opcode::CAT {
            self.build_concat_expression(addr, &instruction)?
        } else if (Opcode::KSTR..=Opcode::KPRI).contains(&op) {
            self.build_const_expression(&instruction)?
        } else if op == Opcode::UGET {
            self.build_upvalue(addr, instruction.cd)
        } else if op == Opcode::USETV {
            self.build_slot(addr, instruction.cd)
        } else if (Opcode::USETS..=Opcode::USETP).contains(&op) {
            self.build_const_expression(&instruction)?
        } else if op == Opcode::FNEW {
            self.build_child(instruction.cd)?
        } else if op == Opcode::TNEW {
            ArenaNode::new_table_constructor(
                self.alloc,
                TableConstructor {
                    array: ArenaNode::new_records(self.alloc, Vec::new()),
                    records: ArenaNode::new_records(self.alloc, Vec::new()),
                    meta: Meta::default(),
                },
            )
        } else if op == Opcode::TDUP {
            self.build_table_copy(instruction.cd)?
        } else if op == Opcode::GGET {
            self.build_global_variable(instruction.cd)
        } else if op.is_table_get() {
            self.build_table_element(addr, &instruction)?
        } else {
            return Err(self.malformed(&format!(
                "unsupported assignment instruction {} at address {addr}",
                op.name()
            )));
        };

        let destination = if instruction.def().a == Mode::Uv {
            self.build_upvalue(addr, instruction.a)
        } else {
            self.build_slot(addr, instruction.a)
        };

        let assignment = Assignment {
            expressions: ArenaNode::new_expressions(self.alloc, vec![expression]),
            destinations: ArenaNode::new_variables(self.alloc, vec![destination]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        };

        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![expression],
        ))
    }

    fn build_knil(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let mut assignment = self.build_range_assignment(addr, instruction.a, instruction.cd);
        let primitive = ArenaNode::new_primitive(self.alloc, PrimitiveKind::Nil);
        assignment.expressions = ArenaNode::new_expressions(self.alloc, vec![primitive]);
        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![primitive],
        ))
    }

    fn build_global_assignment(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let variable = self.build_global_variable(instruction.cd);
        let expression = self.build_slot(addr, instruction.a);
        let assignment = Assignment {
            expressions: ArenaNode::new_expressions(self.alloc, vec![expression]),
            destinations: ArenaNode::new_variables(self.alloc, vec![variable]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        };
        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![expression],
        ))
    }

    fn build_table_assignment(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let destination = self.build_table_element(addr, &instruction)?;
        let expression = self.build_slot(addr, instruction.a);
        let assignment = Assignment {
            expressions: ArenaNode::new_expressions(self.alloc, vec![expression]),
            destinations: ArenaNode::new_variables(self.alloc, vec![destination]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        };
        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![expression],
        ))
    }

    fn build_table_mass_assignment(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let base = instruction.a;
        let table = self.build_slot(addr, base.wrapping_sub(1));
        let destination = ArenaNode::new_table_element(
            self.alloc,
            TableElement {
                table,
                key: ArenaNode::new(self.alloc, Node::MulTres),
                meta: Meta::default(),
            },
        );
        let multres = ArenaNode::new(self.alloc, Node::MulTres);
        let assignment = Assignment {
            expressions: ArenaNode::new_expressions(self.alloc, vec![multres]),
            destinations: ArenaNode::new_variables(self.alloc, vec![destination]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        };
        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![multres],
        ))
    }

    fn build_call(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<Option<(ArenaNode<'a>, Vec<ArenaNode<'a>>)>> {
        let function = self.build_slot(addr, instruction.a);
        let arguments = self.build_call_arguments(addr, &instruction);
        let call = ArenaNode::new_call(
            self.alloc,
            FunctionCall {
                function,
                arguments,
                is_method: false,
                meta: Meta::default(),
            },
        );

        let mut marked = vec![call];

        let statement = if instruction.op <= Opcode::CALL {
            if instruction.b == 0 {
                let destinations = ArenaNode::new_variables(
                    self.alloc,
                    vec![ArenaNode::new(self.alloc, Node::MulTres)],
                );
                let assignment = Assignment {
                    expressions: ArenaNode::new_expressions(self.alloc, vec![call]),
                    destinations,
                    kind: AssignmentKind::Normal,
                    meta: Meta::default(),
                };
                ArenaNode::new_assignment(self.alloc, assignment)
            } else if instruction.b == 1 {
                call
            } else {
                let from_slot = instruction.a;
                let to_slot = instruction.a + instruction.b - 2;
                let mut assignment = self.build_range_assignment(addr, from_slot, to_slot);
                assignment.expressions = ArenaNode::new_expressions(self.alloc, vec![call]);
                ArenaNode::new_assignment(self.alloc, assignment)
            }
        } else {
            let returns = ArenaNode::new_expressions(self.alloc, vec![call]);
            let return_node = ArenaNode::new_return(
                self.alloc,
                Return {
                    returns,
                    meta: Meta::default(),
                },
            );
            marked.push(return_node);
            return_node
        };

        Ok(Some((statement, marked)))
    }

    fn build_call_arguments(&mut self, addr: u32, instruction: &Ins) -> ArenaNode<'a> {
        let base = instruction.a;
        let is_variadic = matches!(instruction.op, Opcode::CALLM | Opcode::CALLMT);
        let mut last_argument_slot = i64::from(base) + i64::from(instruction.cd);
        if !is_variadic {
            last_argument_slot -= 1;
        }

        let mut slot = i64::from(base) + 1;

        // In GC64 mode every call frame reserves a slot right after the
        // function, which the runtime uses to store metadata.
        if self.chunk.header.flags.is_fr2() {
            slot += 1;
            last_argument_slot += 1;
        }

        let mut arguments = Vec::new();
        while slot <= last_argument_slot {
            arguments.push(self.build_slot(addr, slot as u32));
            slot += 1;
        }
        if is_variadic {
            arguments.push(ArenaNode::new(self.alloc, Node::MulTres));
        }

        ArenaNode::new_expressions(self.alloc, arguments)
    }

    fn build_vararg(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let base = instruction.a;
        let last_slot = i64::from(base) + i64::from(instruction.b) - 2;
        let vararg = ArenaNode::new(self.alloc, Node::Vararg);

        let assignment = if last_slot < i64::from(base) {
            let destinations = ArenaNode::new_variables(
                self.alloc,
                vec![ArenaNode::new(self.alloc, Node::MulTres)],
            );
            Assignment {
                expressions: ArenaNode::new_expressions(self.alloc, vec![vararg]),
                destinations,
                kind: AssignmentKind::Normal,
                meta: Meta::default(),
            }
        } else {
            let mut assignment = self.build_range_assignment(addr, base, last_slot as u32);
            assignment.expressions = ArenaNode::new_expressions(self.alloc, vec![vararg]);
            assignment
        };

        Ok((
            ArenaNode::new_assignment(self.alloc, assignment),
            vec![vararg],
        ))
    }

    fn build_return(
        &mut self,
        addr: u32,
        instruction: Ins,
    ) -> Result<(ArenaNode<'a>, Vec<ArenaNode<'a>>)> {
        let base = instruction.a;
        let mut last_slot = i64::from(base) + i64::from(instruction.cd) - 1;
        if instruction.op != Opcode::RETM {
            last_slot -= 1;
        }

        let mut returns = Vec::new();
        let mut slot = i64::from(base);
        while slot <= last_slot {
            returns.push(self.build_slot(addr, slot as u32));
            slot += 1;
        }
        if instruction.op == Opcode::RETM {
            returns.push(ArenaNode::new(self.alloc, Node::MulTres));
        }

        let returns_node = ArenaNode::new_expressions(self.alloc, returns.iter().copied());
        let return_node = ArenaNode::new_return(
            self.alloc,
            Return {
                returns: returns_node,
                meta: Meta::default(),
            },
        );

        let mut marked = vec![return_node];
        marked.extend(returns);
        Ok((return_node, marked))
    }

    fn build_range_assignment(
        &mut self,
        addr: u32,
        from_slot: u32,
        to_slot: u32,
    ) -> Assignment<'a> {
        let mut destinations = Vec::new();
        let mut slot = from_slot;
        while slot <= to_slot {
            destinations.push(self.build_slot(addr, slot));
            slot += 1;
        }
        Assignment {
            expressions: ArenaNode::new_expressions(self.alloc, Vec::new()),
            destinations: ArenaNode::new_variables(self.alloc, destinations),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        }
    }

    // MARK: expressions

    fn build_binary_expression(&mut self, addr: u32, instruction: &Ins) -> Result<ArenaNode<'a>> {
        let kind = binary_operator_kind(instruction.op)
            .ok_or_else(|| self.malformed("unknown binary operator"))?;

        let (left, right) = if instruction.op.is_vn_arith() {
            (
                self.build_slot(addr, instruction.b),
                self.build_numeric_constant(instruction.cd)?,
            )
        } else if instruction.op.is_nv_arith() {
            (
                self.build_numeric_constant(instruction.cd)?,
                self.build_slot(addr, instruction.b),
            )
        } else {
            (
                self.build_slot(addr, instruction.b),
                self.build_slot(addr, instruction.cd),
            )
        };

        Ok(ArenaNode::new_binary(
            self.alloc,
            BinaryOperator {
                kind,
                left,
                right,
                meta: Meta::default(),
            },
        ))
    }

    fn build_bitop_expression(&mut self, addr: u32, instruction: &Ins) -> Result<ArenaNode<'a>> {
        let kind = match instruction.op {
            Opcode::BNOT => {
                let operand = self.build_slot(addr, instruction.cd);
                return Ok(ArenaNode::new_unary(
                    self.alloc,
                    UnaryOperator {
                        kind: UnaryOperatorKind::BitNot,
                        operand,
                        meta: Meta::default(),
                    },
                ));
            }
            Opcode::BAND => BinaryOperatorKind::BitAnd,
            Opcode::BOR => BinaryOperatorKind::BitOr,
            Opcode::BXOR => BinaryOperatorKind::BitXor,
            Opcode::BSHL => BinaryOperatorKind::ShiftLeft,
            Opcode::BSHR => BinaryOperatorKind::ShiftRight,
            Opcode::BSAR => BinaryOperatorKind::ShiftArithmeticRight,
            _ => return Err(self.malformed("unknown bit operator")),
        };

        let left = self.build_slot(addr, instruction.b);
        let right = self.build_slot(addr, instruction.cd);
        Ok(ArenaNode::new_binary(
            self.alloc,
            BinaryOperator {
                kind,
                left,
                right,
                meta: Meta::default(),
            },
        ))
    }

    fn build_concat_expression(&mut self, addr: u32, instruction: &Ins) -> Result<ArenaNode<'a>> {
        let mut slot = instruction.b;
        let mut operator = BinaryOperator {
            kind: BinaryOperatorKind::Concat,
            left: self.build_slot(addr, slot),
            right: self.build_slot(addr, slot + 1),
            meta: Meta::default(),
        };
        slot += 2;

        while slot <= instruction.cd {
            let left = ArenaNode::new_binary(self.alloc, operator);
            let right = self.build_slot(addr, slot);
            operator = BinaryOperator {
                kind: BinaryOperatorKind::Concat,
                left,
                right,
                meta: Meta::default(),
            };
            slot += 1;
        }

        Ok(ArenaNode::new_binary(self.alloc, operator))
    }

    fn build_const_expression(&mut self, instruction: &Ins) -> Result<ArenaNode<'a>> {
        match instruction.def().c {
            Mode::Str => self.build_string_constant(instruction.cd),
            Mode::CData => self.build_cdata_constant(instruction.cd),
            Mode::LitS => Ok(self.build_literal(i64::from(instruction.lits()))),
            Mode::Lit => Ok(self.build_literal(i64::from(instruction.cd))),
            Mode::Num => self.build_numeric_constant(instruction.cd),
            Mode::Pri => Ok(self.build_primitive(u64::from(instruction.cd))),
            _ => Err(self.malformed("unsupported constant operand")),
        }
    }

    fn build_table_element(&mut self, addr: u32, instruction: &Ins) -> Result<ArenaNode<'a>> {
        let table = self.build_slot(addr, instruction.b);
        let key = if instruction.def().c == Mode::Var {
            self.build_slot(addr, instruction.cd)
        } else {
            self.build_const_expression(instruction)?
        };
        Ok(ArenaNode::new_table_element(
            self.alloc,
            TableElement {
                table,
                key,
                meta: Meta::default(),
            },
        ))
    }

    fn build_comparison_expression(
        &mut self,
        addr: u32,
        instruction: &Ins,
    ) -> Result<ArenaNode<'a>> {
        let left = self.build_slot(addr, instruction.a);
        let right = match instruction.def().c {
            Mode::Str => self.build_string_constant(instruction.cd)?,
            Mode::Num => self.build_numeric_constant(instruction.cd)?,
            Mode::Pri => self.build_primitive(u64::from(instruction.cd)),
            _ => self.build_slot(addr, instruction.cd),
        };

        // The comparison opcodes are inverted: the branch taken when the
        // condition holds leads to the *false* target.
        let kind = match instruction.op {
            Opcode::ISLT => BinaryOperatorKind::GreaterOrEqual,
            Opcode::ISGE => BinaryOperatorKind::LessThan,
            Opcode::ISLE => BinaryOperatorKind::GreaterThan,
            Opcode::ISGT => BinaryOperatorKind::LessOrEqual,
            Opcode::ISEQV | Opcode::ISEQS | Opcode::ISEQN | Opcode::ISEQP => {
                BinaryOperatorKind::NotEqual
            }
            Opcode::ISNEV | Opcode::ISNES | Opcode::ISNEN | Opcode::ISNEP => {
                BinaryOperatorKind::Equal
            }
            _ => return Err(self.malformed("not a comparison instruction")),
        };

        Ok(ArenaNode::new_binary(
            self.alloc,
            BinaryOperator {
                kind,
                left,
                right,
                meta: Meta::default(),
            },
        ))
    }

    fn build_unary_expression(&mut self, addr: u32, instruction: &Ins) -> Result<ArenaNode<'a>> {
        let variable = self.build_slot(addr, instruction.cd);

        // Mind the inversion: these copy the value unchanged and only test it.
        if matches!(instruction.op, Opcode::ISFC | Opcode::ISF | Opcode::MOV) {
            return Ok(variable);
        }

        let kind = match instruction.op {
            Opcode::ISTC | Opcode::IST | Opcode::NOT => UnaryOperatorKind::Not,
            Opcode::UNM => UnaryOperatorKind::Minus,
            Opcode::ISTYPE => UnaryOperatorKind::ToString,
            Opcode::ISNUM => UnaryOperatorKind::ToNumber,
            Opcode::LEN => UnaryOperatorKind::Length,
            _ => return Err(self.malformed("not a unary instruction")),
        };

        Ok(ArenaNode::new_unary(
            self.alloc,
            UnaryOperator {
                kind,
                operand: variable,
                meta: Meta::default(),
            },
        ))
    }

    fn build_child(&mut self, index: u32) -> Result<ArenaNode<'a>> {
        let child = match self.kgc(index)? {
            Const::Child(child) => *child,
            _ => return Err(self.malformed("FNEW does not refer to a prototype")),
        };
        build_function(self.alloc, self.chunk, child)
    }

    fn build_table_copy(&mut self, index: u32) -> Result<ArenaNode<'a>> {
        let table = match self.kgc(index)? {
            Const::Table(table) => table,
            _ => return Err(self.malformed("TDUP does not refer to a table")),
        };

        let mut array = Vec::new();
        for value in &table.array {
            let value = self.build_table_record_item(value);
            array.push(ArenaNode::new_array_record(
                self.alloc,
                ArrayRecord {
                    value,
                    meta: Meta::default(),
                },
            ));
        }

        let mut hash = Vec::new();
        for (key, value) in &table.hash {
            hash.push(ArenaNode::new_table_record(
                self.alloc,
                TableRecord {
                    key: self.build_table_record_item(key),
                    value: self.build_table_record_item(value),
                    meta: Meta::default(),
                },
            ));
        }

        Ok(ArenaNode::new_table_constructor(
            self.alloc,
            TableConstructor {
                array: ArenaNode::new_records(self.alloc, array),
                records: ArenaNode::new_records(self.alloc, hash),
                meta: Meta::default(),
            },
        ))
    }

    fn build_table_record_item(&self, value: &ConstKey<'a>) -> ArenaNode<'a> {
        match value {
            ConstKey::Nil | ConstKey::KeyMarker => {
                ArenaNode::new_primitive(self.alloc, PrimitiveKind::Nil)
            }
            ConstKey::False => ArenaNode::new_primitive(self.alloc, PrimitiveKind::False),
            ConstKey::True => ArenaNode::new_primitive(self.alloc, PrimitiveKind::True),
            ConstKey::Int(number) => ArenaNode::new_constant(
                self.alloc,
                Constant {
                    value: ConstantValue::Integer(*number),
                    meta: Meta::default(),
                },
            ),
            ConstKey::Float(number) => ArenaNode::new_constant(
                self.alloc,
                Constant {
                    value: ConstantValue::Float(*number),
                    meta: Meta::default(),
                },
            ),
            // A template table borrows its strings from the prototype instead
            // of copying them into the arena.
            ConstKey::Str(bytes) => ArenaNode::new_constant(
                self.alloc,
                Constant {
                    value: ConstantValue::String(bytes),
                    meta: Meta::default(),
                },
            ),
        }
    }

    fn build_slot(&self, addr: u32, slot: u32) -> ArenaNode<'a> {
        let identifier =
            Identifier::new(self.alloc, IdentifierKind::Slot, slot, Meta::new(addr, 0));
        ArenaNode::new_identifier(self.alloc, identifier)
    }

    fn build_upvalue(&self, addr: u32, slot: u32) -> ArenaNode<'a> {
        let name = self.prototype.debug.upvalue_name(slot);
        let mut identifier = Identifier::new(
            self.alloc,
            IdentifierKind::Upvalue,
            slot,
            Meta::new(addr, 0),
        );
        identifier.name = name;
        ArenaNode::new_identifier(self.alloc, identifier)
    }

    fn build_global_variable(&self, index: u32) -> ArenaNode<'a> {
        let mut identifier =
            Identifier::new(self.alloc, IdentifierKind::Builtin, 0, Meta::default());
        identifier.name = Some("_env");
        let table = ArenaNode::new_identifier(self.alloc, identifier);
        let key = self.build_string_constant(index).unwrap_or_else(|_| {
            ArenaNode::new_constant(
                self.alloc,
                Constant {
                    value: ConstantValue::String(&[]),
                    meta: Meta::default(),
                },
            )
        });
        ArenaNode::new_table_element(
            self.alloc,
            TableElement {
                table,
                key,
                meta: Meta::default(),
            },
        )
    }

    fn build_string_constant(&self, index: u32) -> Result<ArenaNode<'a>> {
        match self.kgc(index)? {
            // The string is borrowed from the prototype's constants rather than
            // copied into the arena.
            Const::Str(bytes) => Ok(ArenaNode::new_constant(
                self.alloc,
                Constant {
                    value: ConstantValue::String(bytes),
                    meta: Meta::default(),
                },
            )),
            _ => Err(self.malformed("expected a string constant")),
        }
    }

    fn build_cdata_constant(&self, index: u32) -> Result<ArenaNode<'a>> {
        let value = match self.kgc(index)? {
            Const::Int64(number) => number.to_string(),
            Const::Uint64(number) => number.to_string(),
            Const::Complex(real, imaginary) => format!("{real}+{imaginary}i"),
            _ => return Err(self.malformed("expected a cdata constant")),
        };
        let bytes = self.alloc.alloc_slice_copy(value.as_bytes());
        Ok(ArenaNode::new_constant(
            self.alloc,
            Constant {
                value: ConstantValue::CData(bytes),
                meta: Meta::default(),
            },
        ))
    }

    fn build_numeric_constant(&self, index: u32) -> Result<ArenaNode<'a>> {
        let value = match self.knum(index)? {
            NumConst::Int(number) => ConstantValue::Integer(number),
            NumConst::Float(number) => ConstantValue::Float(number),
        };
        Ok(ArenaNode::new_constant(
            self.alloc,
            Constant {
                value,
                meta: Meta::default(),
            },
        ))
    }

    fn build_literal(&self, value: i64) -> ArenaNode<'a> {
        ArenaNode::new_constant(
            self.alloc,
            Constant {
                value: ConstantValue::Integer(value as i32),
                meta: Meta::default(),
            },
        )
    }

    fn build_primitive(&self, value: u64) -> ArenaNode<'a> {
        let kind = match value {
            1 => PrimitiveKind::False,
            2 => PrimitiveKind::True,
            _ => PrimitiveKind::Nil,
        };
        ArenaNode::new_primitive(self.alloc, kind)
    }

    // MARK: instruction repair passes

    /// LuaJIT sometimes emits `constant < variable`; rewrite it as
    /// `variable > constant`.
    fn fix_inverted_comparison_expressions(&mut self) {
        for index in 0..self.instructions.len() {
            let instruction = self.instructions[index];
            if !(Opcode::ISLT..=Opcode::ISGT).contains(&instruction.op) {
                continue;
            }

            let left_slot = instruction.a;
            let right_slot = instruction.cd;

            let inverted = index > 0 && {
                let preceding = self.instructions[index - 1];
                preceding.a == left_slot
                    && ((Opcode::UNM..=Opcode::POW).contains(&preceding.op)
                        || (Opcode::KSHORT..=Opcode::KNUM).contains(&preceding.op))
            };

            if !inverted {
                continue;
            }

            let mut fixed = instruction;
            fixed.a = right_slot;
            fixed.cd = left_slot;
            fixed.op = match instruction.op {
                Opcode::ISGT => Opcode::ISLT,
                Opcode::ISGE => Opcode::ISLE,
                Opcode::ISLT => Opcode::ISGT,
                Opcode::ISLE => Opcode::ISGE,
                other => other,
            };
            self.instructions[index] = fixed;
        }
    }

    /// A `repeat ... until true` loop has no conditional jump back to the loop
    /// head; synthesize the missing branch so the loop can be recognized.
    fn fix_broken_repeat_until_loops(&mut self) -> Result<()> {
        let mut index = 1usize;
        while index < self.instructions.len() {
            let instruction = self.instructions[index];
            if instruction.op != Opcode::LOOP {
                index += 1;
                continue;
            }

            let loop_exit_addr = self.jump_destination(index as u32, &instruction)? as usize;
            if loop_exit_addr <= index + 1 {
                index += 1;
                continue;
            }
            let loop_condition_addr = loop_exit_addr - 1;
            let condition = self.instruction_at(loop_condition_addr)?;

            if condition.op == Opcode::JMP {
                index += 1;
                continue;
            }

            // The instruction before the exit is the loop condition only when
            // it is a branch. Anything else means the loop already ends in
            // ordinary code, so there is nothing to repair.
            if !matches!(condition.op, Opcode::UCLO | Opcode::ISNEXT) {
                index += 1;
                continue;
            }

            let destination =
                self.jump_destination(loop_condition_addr as u32, &condition)? as usize;
            if destination <= index {
                index += 1;
                continue;
            }

            let fixed_condition = Ins::new_ad(Opcode::ISF, 0, SLOT_TRUE);

            let mut fixed_jump = Ins::new_ad(Opcode::JMP, 0, 0);
            fixed_jump.set_jump_offset(index as i32 - loop_condition_addr as i32 - 1);

            let insertion_index = loop_condition_addr + 1;
            self.insert_instruction(insertion_index, fixed_jump);
            self.insert_instruction(insertion_index, fixed_condition);

            self.adjust_repeat_until_breaks(index + 1, insertion_index, 2)?;

            index += 1;
        }
        Ok(())
    }

    fn adjust_repeat_until_breaks(
        &mut self,
        start: usize,
        insertion_index: usize,
        shift: i32,
    ) -> Result<()> {
        // `break` statements in such a loop point at the same exit as
        // ordinary jumps, so the jumps have to be matched up carefully.
        let mut leading_jump = false;
        for j in start..insertion_index {
            let checked = self.instructions[j];
            if checked.op != Opcode::JMP {
                leading_jump = false;
                continue;
            }

            if !leading_jump {
                let destination = self.jump_destination(j as u32, &checked)? as usize;
                if checked.jump_offset() >= shift && destination == insertion_index + shift as usize
                {
                    let next_index = j + 1;
                    let following = self.instruction_at(next_index)?;
                    if following.op == Opcode::JMP {
                        let following_destination =
                            self.jump_destination(next_index as u32, &following)? as usize;
                        if following_destination < destination {
                            leading_jump = true;
                            continue;
                        } else if following_destination == destination {
                            leading_jump = false;
                            continue;
                        }
                    }

                    if !self.has_else_break(next_index, insertion_index, destination, shift)? {
                        let mut fixed = self.instructions[j];
                        fixed.set_jump_offset(fixed.jump_offset() - shift);
                        self.instructions[j] = fixed;
                    }
                }
            }
            leading_jump = true;
        }
        Ok(())
    }

    fn has_else_break(
        &self,
        start: usize,
        end: usize,
        destination: usize,
        shift: i32,
    ) -> Result<bool> {
        let mut previous_jump = false;
        for k in start..end {
            let following = self.instructions[k];
            if following.op == Opcode::JMP {
                if !previous_jump {
                    previous_jump = true;
                } else {
                    let following_destination =
                        self.jump_destination(k as u32, &following)? as usize;
                    if following.jump_offset() >= shift && following_destination == destination {
                        return Ok(true);
                    }
                    previous_jump = false;
                }
            } else {
                if previous_jump {
                    let last = self.instructions[k - 1];
                    let last_destination = self.jump_destination((k - 1) as u32, &last)? as usize;
                    if last_destination < destination {
                        return Ok(false);
                    }
                }
                previous_jump = false;
            }
        }
        Ok(false)
    }

    /// Repairs the `var = var <cmp> const and (op) var or var` sequence that
    /// LuaJIT emits for `x = a < b and c or d` style expressions.
    fn fix_broken_unary_expressions(&mut self) -> Result<()> {
        let mut index = 3usize;
        while index < self.instructions.len() {
            if index + 2 >= self.instructions.len() {
                break;
            }

            let instruction = self.instructions[index];
            let previous = self.instructions[index - 1];
            if instruction.op != Opcode::ISTC
                || !(Opcode::ADDVN..=Opcode::CAT).contains(&previous.op)
            {
                index += 1;
                continue;
            }

            // Look for a jump that precedes the broken condition.
            let mut leading_jump_index = None;
            for offset in 1..index {
                let candidate = self.instructions[index - offset];
                if candidate.op == Opcode::JMP {
                    leading_jump_index = Some(index - offset);
                    break;
                } else if !(Opcode::ADDVN..=Opcode::CAT).contains(&candidate.op) {
                    break;
                }
            }

            let condition_jump = self.instructions[index + 1];
            if !matches!(
                condition_jump.op,
                Opcode::JMP | Opcode::UCLO | Opcode::ISNEXT
            ) {
                index += 1;
                continue;
            }
            let destination = self.jump_destination((index + 1) as u32, &condition_jump)?;

            let Some(leading_index) = leading_jump_index else {
                index += 1;
                continue;
            };

            if destination != index as u32 + 2 {
                index += 1;
                continue;
            }

            let leading = self.instructions[leading_index];
            let leading_destination = self.jump_destination(leading_index as u32, &leading)?;

            let remove = if destination == leading_destination {
                true
            } else {
                // The expression sits in an `else` body, so one more jump is
                // involved.
                let extra = self.instructions[index + 2];
                extra.op == Opcode::JMP
                    && self.jump_destination((index + 2) as u32, &extra)? == leading_destination
            };

            if remove {
                let mut fixed = self.instructions[index - 1];
                fixed.a = instruction.a;
                self.instructions[index - 1] = fixed;
                self.remove_instruction(index + 1);
                self.remove_instruction(index);
            }

            index += 1;
        }
        Ok(())
    }

    fn insert_instruction(&mut self, index: usize, instruction: Ins) {
        self.instructions.insert(index, instruction);
        if index > 0 && index <= self.line_map.len() {
            let line = self.line_map[index - 1];
            self.line_map.insert(index, line);
        }
        self.shift_warp_destinations(1, index);
        self.shift_variable_info(1, index);
        self.debug_modified = true;
    }

    fn remove_instruction(&mut self, index: usize) -> Ins {
        let removed = self.instructions.remove(index);
        if index < self.line_map.len() {
            self.line_map.remove(index);
        }
        self.shift_warp_destinations(-1, index);
        self.shift_variable_info(-1, index);
        self.debug_modified = true;
        removed
    }

    fn shift_warp_destinations(&mut self, shift: i32, modified_index: usize) {
        for (current_index, instruction) in self.instructions.iter_mut().enumerate() {
            if !is_warp(instruction.op) {
                continue;
            }
            // A non branching `UCLO` always falls through.
            if instruction.op == Opcode::UCLO && instruction.jump_offset() == 0 {
                continue;
            }

            let offset = instruction.jump_offset();
            if current_index < modified_index && offset >= 0 {
                let destination = current_index as i64 + i64::from(offset) + 1;
                if destination > modified_index as i64
                    || (destination == modified_index as i64 && shift > 0)
                {
                    instruction.set_jump_offset(offset + shift);
                }
            } else if current_index >= modified_index && offset < 0 {
                let destination = current_index as i64 + i64::from(offset) - i64::from(shift) + 1;
                if destination < modified_index as i64
                    || (destination == modified_index as i64 && shift > 0)
                {
                    instruction.set_jump_offset(offset - shift);
                }
            }
        }
    }

    fn shift_variable_info(&mut self, shift: i32, modified_index: usize) {
        for info in &mut self.variables {
            if info.end_addr as usize > modified_index
                || (shift > 0 && info.end_addr as usize == modified_index)
            {
                info.end_addr = info.end_addr.saturating_add_signed(shift);
            }
            if info.start_addr as usize > modified_index
                || (shift > 0 && info.start_addr as usize == modified_index)
            {
                info.start_addr = info.start_addr.saturating_add_signed(shift);
            }
        }
    }
}

// MARK: operator lookup

fn binary_operator_kind(op: Opcode) -> Option<BinaryOperatorKind> {
    use BinaryOperatorKind::*;
    Some(match op {
        Opcode::ADDVN | Opcode::ADDNV | Opcode::ADDVV => Add,
        Opcode::SUBVN | Opcode::SUBNV | Opcode::SUBVV => Subtract,
        Opcode::MULVN | Opcode::MULNV | Opcode::MULVV => Multiply,
        Opcode::DIVVN | Opcode::DIVNV | Opcode::DIVVV => Division,
        Opcode::MODVN | Opcode::MODNV | Opcode::MODVV => Mod,
        Opcode::POW => Pow,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::debuginfo::VarKind;
    use crate::bytecode::{Constants, Header, HeaderFlags, Magic, ProtoFlags};

    fn make_chunk<'a>(
        alloc: &'a Allocator,
        instructions: Vec<Ins>,
        debug: &'a DebugInfo<'a>,
    ) -> Chunk<'a> {
        let prototype = alloc.alloc(Prototype {
            flags: ProtoFlags::default(),
            num_params: 0,
            frame_size: 4,
            first_line: 1,
            num_lines: 10,
            instructions: ArenaVec::from_iter_in(instructions, &alloc),
            constants: Constants::new_in(alloc),
            debug,
        });
        Chunk {
            header: Header {
                magic: Magic::LuaJit,
                version: 2,
                flags: HeaderFlags::default(),
                name: None,
            },
            root: prototype,
        }
    }

    #[test]
    fn stripped_repeat_until_repair_does_not_panic() {
        let alloc = Allocator::default();
        let mut loop_ins = Ins::new_ad(Opcode::LOOP, 0, 0);
        loop_ins.set_jump_target(1, 3);
        let mut uclo = Ins::new_ad(Opcode::UCLO, 0, 0);
        uclo.set_jump_target(2, 3);

        let instructions = vec![
            Ins::new_ad(Opcode::FUNCF, 4, 0),
            loop_ins,
            uclo,
            Ins::new_ad(Opcode::RET0, 0, 1),
        ];
        let debug = alloc.alloc(DebugInfo::new_in(&alloc));
        let chunk = make_chunk(&alloc, instructions, debug);

        let root = build(&alloc, &chunk).expect("stripped repair should succeed");
        let Node::FunctionDefinition(def) = &*root.borrow() else {
            panic!("expected function definition");
        };
        assert_eq!(def.instruction_count, 6);
        assert!(def.debug.is_empty());
    }

    #[test]
    fn stripped_unary_repair_does_not_panic() {
        let alloc = Allocator::default();
        let mut leading = Ins::new_ad(Opcode::JMP, 0, 0);
        leading.set_jump_target(1, 5);
        let mut cond_jump = Ins::new_ad(Opcode::JMP, 0, 0);
        cond_jump.set_jump_target(4, 5);

        let instructions = vec![
            Ins::new_ad(Opcode::FUNCF, 4, 0),
            leading,
            Ins::new_abc(Opcode::ADDVV, 0, 1, 2),
            Ins::new_ad(Opcode::ISTC, 3, 0),
            cond_jump,
            Ins::new_ad(Opcode::RET0, 0, 1),
        ];
        let debug = alloc.alloc(DebugInfo::new_in(&alloc));
        let chunk = make_chunk(&alloc, instructions, debug);

        let root = build(&alloc, &chunk).expect("stripped unary repair should succeed");
        let Node::FunctionDefinition(def) = &*root.borrow() else {
            panic!("expected function definition");
        };
        assert_eq!(def.instruction_count, 4);
    }

    #[test]
    fn shifted_debug_info_is_preserved_after_repair() {
        let arena = Allocator::default();
        let alloc = &arena;
        let mut loop_ins = Ins::new_ad(Opcode::LOOP, 0, 0);
        loop_ins.set_jump_target(1, 3);
        let mut uclo = Ins::new_ad(Opcode::UCLO, 0, 0);
        uclo.set_jump_target(2, 3);

        let instructions = vec![
            Ins::new_ad(Opcode::FUNCF, 4, 0),
            loop_ins,
            uclo,
            Ins::new_ad(Opcode::RET0, 0, 1),
        ];
        let debug = alloc.alloc(DebugInfo {
            addr_to_line: ArenaVec::from_iter_in([0, 10, 11, 12], &alloc),
            upvalue_names: ArenaVec::new_in(&alloc),
            variable_info: ArenaVec::from_iter_in(
                [
                    VariableInfo {
                        start_addr: 1,
                        end_addr: 3,
                        kind: VarKind::Visible,
                        name: "x",
                    },
                    VariableInfo {
                        start_addr: 3,
                        end_addr: 4,
                        kind: VarKind::Visible,
                        name: "y",
                    },
                ],
                &alloc,
            ),
        });
        let chunk = make_chunk(alloc, instructions, debug);

        let root = build(alloc, &chunk).expect("repair with debug info should succeed");
        let Node::FunctionDefinition(def) = &*root.borrow() else {
            panic!("expected function definition");
        };
        assert_eq!(def.instruction_count, 6);
        assert_eq!(def.debug.addr_to_line.len(), 6);
        assert_eq!(
            (
                def.debug.variable_info[0].start_addr,
                def.debug.variable_info[0].end_addr
            ),
            (1, 5)
        );
        assert_eq!(
            (
                def.debug.variable_info[1].start_addr,
                def.debug.variable_info[1].end_addr
            ),
            (5, 6)
        );
    }

    #[test]
    fn malformed_prototypes_return_error_instead_of_panicking() {
        let alloc = Allocator::default();
        let debug = alloc.alloc(DebugInfo::new_in(&alloc));

        let header_only = make_chunk(&alloc, vec![Ins::new_ad(Opcode::FUNCF, 4, 0)], debug);
        assert!(build(&alloc, &header_only).is_err());

        let mut oob_loop = Ins::new_ad(Opcode::LOOP, 0, 0);
        oob_loop.set_jump_target(1, 99);
        let bad_loop = make_chunk(
            &alloc,
            vec![
                Ins::new_ad(Opcode::FUNCF, 4, 0),
                oob_loop,
                Ins::new_ad(Opcode::RET0, 0, 1),
            ],
            debug,
        );
        assert!(build(&alloc, &bad_loop).is_err());

        let mut back_loop = Ins::new_ad(Opcode::LOOP, 0, 0);
        back_loop.set_jump_target(1, 0);
        let backward_loop = make_chunk(
            &alloc,
            vec![
                Ins::new_ad(Opcode::FUNCF, 4, 0),
                back_loop,
                Ins::new_ad(Opcode::RET0, 0, 1),
            ],
            debug,
        );
        let _ = build(&alloc, &backward_loop);

        let mut iterl = Ins::new_ad(Opcode::ITERL, 2, 0);
        iterl.set_jump_target(2, 1);
        let zero_b_iter = make_chunk(
            &alloc,
            vec![
                Ins::new_ad(Opcode::FUNCF, 4, 0),
                Ins::new_abc(Opcode::ITERC, 2, 0, 0),
                iterl,
                Ins::new_ad(Opcode::RET0, 0, 1),
            ],
            debug,
        );
        let _ = build(&alloc, &zero_b_iter);
    }
}
