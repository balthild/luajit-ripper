//! Recovers local variables from the debug information.
//!
//! This is a port of ljd's `ast/locals.py`. The bytecode addresses of the
//! statements are used to look up which source variable lives in which
//! register at that point, so a slot identifier can be given the name the
//! author used.
//!
//! LuaJIT numbers registers, not variables: everything the compiler keeps on
//! the stack shares one register file, and a register holds different variables
//! over time. `mark_locals` therefore walks the AST in order, remembers every
//! register reference it has seen, and resolves them once the variable that
//! lives there becomes known. `mark_local_definitions` then decides which of
//! the resulting locals are introduced by an assignment.

use std::collections::{BTreeMap, HashMap};

use oxc_allocator::Allocator;

use super::ext::*;
use super::nodes::*;
use super::traverse::Visitor;
use crate::bytecode::{DebugInfo, VarKind};

// MARK: entry points

/// Gives every register reference its source level name, where one is known.
pub fn mark_locals<'a>(root: ArenaNode<'a>, alt_mode: bool) {
    root.traverse(&mut LocalsMarker::new(alt_mode));
}

/// Turns the assignments that introduce a variable into `local` definitions.
pub fn mark_local_definitions<'a>(alloc: &'a Allocator, root: ArenaNode<'a>) {
    root.traverse(&mut LocalDefinitionsMarker::new(alloc));
}

// MARK: naming registers

struct LocalsState<'a> {
    /// Register references that have not been resolved to a variable yet.
    pending_slots: BTreeMap<u32, Vec<ArenaNode<'a>>>,
    debug: Option<&'a DebugInfo<'a>>,
    /// Address of the node that is currently being visited, `None` while unknown.
    addr: Option<u32>,
}

impl LocalsState<'_> {
    fn new() -> Self {
        LocalsState {
            pending_slots: BTreeMap::new(),
            debug: None,
            addr: None,
        }
    }
}

struct LocalsMarker<'a> {
    states: Vec<LocalsState<'a>>,
    alt_mode: bool,
}

impl<'a> LocalsMarker<'a> {
    fn new(alt_mode: bool) -> Self {
        LocalsMarker {
            states: Vec::new(),
            alt_mode,
        }
    }

    fn state(&mut self) -> &mut LocalsState<'a> {
        self.states
            .last_mut()
            .expect("a function is always entered")
    }

    /// Names the pending register references using the variables that are alive
    /// at `addr`, and forgets the ones that have been dealt with.
    fn process_slots(&mut self, addr: u32) {
        let alt_mode = self.alt_mode;
        let state = self.state();
        let Some(debug) = state.debug else {
            return;
        };

        let mut resolved = Vec::new();
        let mut named = Vec::new();
        for (slot, nodes) in &state.pending_slots {
            let Some(variable) = debug.local_name(addr, *slot, alt_mode) else {
                continue;
            };
            resolved.push(*slot);
            if variable.kind == VarKind::Internal {
                continue;
            }
            named.push((variable.name, variable.end_addr, nodes.clone()));
        }

        for slot in resolved {
            state.pending_slots.remove(&slot);
        }

        for (name, end_addr, nodes) in named {
            for node in nodes {
                if let Node::Identifier(identifier) = &mut *node.borrow_mut() {
                    identifier.name = Some(name);
                    identifier.kind = IdentifierKind::Local;
                    identifier.local_end = Some(end_addr);
                }
            }
        }
    }

    fn reset_slot(&mut self, slot: u32) {
        self.state().pending_slots.remove(&slot);
    }

    fn reset_slots(&mut self, slots: &[ArenaNode<'a>]) {
        let slots: Vec<u32> = slots
            .iter()
            .filter_map(|node| node.identifier_kind_and_slot())
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            self.reset_slot(slot);
        }
    }

    /// Registers the address of a node, and resolves the pending references
    /// when it starts a new statement.
    ///
    /// Statements are visited on entry and on exit, so that both the address
    /// before and the one after it are taken into account.
    fn process_worthy_node(&mut self, node: ArenaNode<'a>) {
        let Some(addr) = node.borrow().addr() else {
            return;
        };
        if node.is_identifier() {
            return;
        }

        if self.state().addr.is_none_or(|current| current < addr) {
            self.state().addr = Some(addr);
        }
        if !self.alt_mode {
            self.process_slots(addr);
        }
    }
}

impl<'a> Visitor<'a> for LocalsMarker<'a> {
    fn visit(&mut self, node: ArenaNode<'a>) -> bool {
        self.process_worthy_node(node);

        let borrowed = node.borrow();
        match &*borrowed {
            Node::FunctionDefinition(inner) => {
                let debug = inner.debug;
                drop(borrowed);
                self.states.push(LocalsState::new());
                self.state().debug = Some(debug);
            }
            Node::Variables(_) | Node::Identifiers(_) => {
                drop(borrowed);
                // Last chance for a `local a = a + 1` style assignment.
                if let Some(addr) = self.state().addr {
                    self.process_slots(addr);
                }
                self.reset_slots(&node.list_contents());
            }
            Node::NumericLoopWarp(inner) => {
                let slot = inner.index.identifier_kind_and_slot().map(|(_, slot)| slot);
                drop(borrowed);
                if let Some(slot) = slot {
                    self.reset_slot(slot);
                }
            }
            Node::Identifier(identifier) if identifier.kind == IdentifierKind::Slot => {
                let slot = identifier.slot;
                drop(borrowed);
                self.state()
                    .pending_slots
                    .entry(slot)
                    .or_default()
                    .push(node);
            }
            _ => {}
        }

        true
    }

    fn leave(&mut self, node: ArenaNode<'a>) {
        let borrowed = node.borrow();
        match &*borrowed {
            Node::FunctionDefinition(inner) => {
                let addr = if self.alt_mode {
                    inner.instruction_count.checked_sub(1)
                } else {
                    Some(inner.instruction_count)
                };
                drop(borrowed);
                if let Some(addr) = addr.and_then(|addr| u32::try_from(addr).ok()) {
                    self.process_slots(addr);
                }
                self.states.pop();
            }
            Node::NumericFor(_) | Node::IteratorFor(_) if self.alt_mode => {
                drop(borrowed);
                if let Some(addr) = node.find_addr() {
                    self.process_slots(addr);
                }
            }
            Node::Assignment(inner) if self.alt_mode => {
                let count = inner
                    .destinations
                    .borrow()
                    .list()
                    .map_or(0, |items| items.len());
                drop(borrowed);
                for _ in 0..count {
                    let (a, b) = match self.state().addr {
                        Some(addr) => (addr + 1, addr + 2),
                        None => (0, 1),
                    };
                    self.process_slots(a);
                    self.process_slots(b);
                }
            }
            _ => {}
        }

        self.process_worthy_node(node);
    }
}

// MARK: marking definitions

struct DefinitionsState<'a> {
    /// For every register, the variable it holds, if one is known.
    ///
    /// The name is part of the key: a register reused for another variable
    /// after a `UCLO` close holds a different variable under the same slot.
    known_locals: HashMap<(u32, Option<&'a str>), Option<u32>>,
    addr: u32,
}

impl<'a> DefinitionsState<'a> {
    fn new() -> Self {
        DefinitionsState {
            known_locals: HashMap::new(),
            addr: 0,
        }
    }
}

struct LocalDefinitionsMarker<'a> {
    alloc: &'a Allocator,
    states: Vec<DefinitionsState<'a>>,
    path: Vec<ArenaNode<'a>>,
}

impl<'a> LocalDefinitionsMarker<'a> {
    fn new(alloc: &'a Allocator) -> Self {
        LocalDefinitionsMarker {
            alloc,
            states: Vec::new(),
            path: Vec::new(),
        }
    }

    fn state(&mut self) -> &mut DefinitionsState<'a> {
        self.states
            .last_mut()
            .expect("a function is always entered")
    }

    /// Records that `local` now lives in its register.
    ///
    /// Returns whether the same variable was already living there, which means
    /// the assignment writes to a local instead of declaring one.
    fn update_known_locals(&mut self, local: ArenaNode<'a>, addr: u32) -> bool {
        let (slot, name, end_addr) = {
            let borrowed = local.borrow();
            let Node::Identifier(identifier) = &*borrowed else {
                return false;
            };
            (identifier.slot, identifier.name, identifier.local_end)
        };

        // A register reused for another variable after a `UCLO` close holds a
        // different variable under the same slot; only the same name counts
        // as the same variable.
        let previous = self.state().known_locals.insert((slot, name), end_addr);

        match previous.flatten() {
            Some(end) => end > addr,
            None => false,
        }
    }

    /// Splits an assignment that declares a local and writes to an existing one
    /// at the same time, which Lua cannot express in a single statement.
    fn split_assignment(
        &mut self,
        statement: ArenaNode<'a>,
        destinations: &[ArenaNode<'a>],
        slot_index: usize,
    ) {
        let new_statement = {
            let borrowed = statement.borrow();
            let Node::Assignment(inner) = &*borrowed else {
                return;
            };
            let new_destinations = ArenaNode::new_variables(
                self.alloc,
                destinations[slot_index + 1..].iter().copied(),
            );
            ArenaNode::new_assignment(
                self.alloc,
                Assignment {
                    expressions: inner.expressions,
                    destinations: new_destinations,
                    kind: inner.kind,
                    meta: inner.meta,
                },
            )
        };

        let old_destinations =
            ArenaNode::new_variables(self.alloc, destinations[..=slot_index].iter().copied());
        if let Node::Assignment(inner) = &mut *statement.borrow_mut() {
            inner.destinations = old_destinations;
        }

        // The statement has to stay where it is, which is inside the list the
        // path points at.
        for index in (1..self.path.len()).rev() {
            let holder = self.path[index];
            let position = holder
                .borrow()
                .list()
                .and_then(|items| items.iter().position(|item| *item == statement));
            if let Some(position) = position {
                holder.borrow_mut().list_insert(position + 1, new_statement);
                return;
            }
        }
    }

    /// Handles an assignment statement: decides whether it declares a local and
    /// splits it when it mixes both cases.
    fn visit_assignment(
        &mut self,
        node: ArenaNode<'a>,
        destinations: Vec<ArenaNode<'a>>,
        addr: Option<u32>,
    ) {
        let Some(first) = destinations.first().copied() else {
            return;
        };

        // The address of the destination wins, if it has one: the debug
        // information may have moved on since the statement started.
        if let Some(dst_addr) = first.borrow().addr()
            && dst_addr != self.state().addr
        {
            self.state().addr = dst_addr;
        }
        let addr = addr.unwrap_or(self.state().addr);

        if first.identifier_kind() != Some(IdentifierKind::Local) {
            return;
        }

        let mut known_slot = self.update_known_locals(first, addr);
        let mut split_at = None;
        for (slot_index, slot) in destinations[1..].iter().enumerate() {
            let slot_is_local = slot.identifier_kind() == Some(IdentifierKind::Local);
            let also_known = slot_is_local && self.update_known_locals(*slot, addr);

            if !known_slot && (!slot_is_local || also_known) {
                // The variable is unknown, so it cannot be declared together
                // with the ones before it.
                split_at = Some(slot_index);
                break;
            }
            if !slot_is_local {
                return;
            }
            debug_assert_eq!(known_slot, also_known);
            known_slot = also_known;
        }

        if let Some(slot_index) = split_at {
            self.split_assignment(node, &destinations, slot_index);
            return;
        }

        if !known_slot && let Node::Assignment(inner) = &mut *node.borrow_mut() {
            inner.kind = AssignmentKind::LocalDefinition;
        }
    }

    /// Registers the variables a loop introduces.
    fn register_loop_variables(&mut self, variables: Vec<ArenaNode<'a>>, addr: Option<u32>) {
        let Some(addr) = addr else {
            return;
        };
        for variable in variables {
            if variable.identifier_kind() == Some(IdentifierKind::Local) {
                self.update_known_locals(variable, addr);
            }
        }
    }
}

impl<'a> Visitor<'a> for LocalDefinitionsMarker<'a> {
    fn visit(&mut self, node: ArenaNode<'a>) -> bool {
        if let Some(addr) = node.borrow().addr() {
            self.state().addr = addr;
        }
        self.path.push(node);

        let borrowed = node.borrow();
        match &*borrowed {
            Node::FunctionDefinition(inner) => {
                let arguments = inner.arguments.list_contents();
                drop(borrowed);
                self.states.push(DefinitionsState::new());
                for argument in arguments {
                    // Arguments are live from the first instruction on.
                    if argument.is_identifier() {
                        self.update_known_locals(argument, 1);
                    }
                }
            }
            Node::IteratorFor(inner) => {
                let variables = inner.identifiers.list_contents();
                let addr = borrowed.addr();
                drop(borrowed);
                self.register_loop_variables(variables, addr);
            }
            Node::NumericFor(inner) => {
                let variable = inner.variable;
                let addr = borrowed.addr();
                drop(borrowed);
                self.register_loop_variables(vec![variable], addr);
            }
            Node::Assignment(inner) => {
                let destinations = inner.destinations.list_contents();
                let addr = borrowed.addr();
                drop(borrowed);
                self.visit_assignment(node, destinations, addr);
            }
            _ => {}
        }

        true
    }

    fn leave(&mut self, node: ArenaNode<'a>) {
        self.path.pop();

        if node.is_function_definition() {
            self.states.pop();
        }
    }
}
