//! Ties a captured register to the function that owns it.
//!
//! A stripped dump still records, for every upvalue, whether it names a
//! register of the enclosing function and which one. Nothing read it, so a
//! parent wrote `slot2` and its child wrote `uv0` for the same storage: two
//! unrelated globals once the source is compiled again.
//!
//! Naming both sides alike is not enough. A register a child captures is read
//! from outside the statement that wrote it, so it has to stay a variable:
//! marking it as a named local is what stops [`super::slotworks`] folding it
//! into its one use.
//!
//! That names the register for the whole function, which only holds while it
//! really contains one variable. LuaJIT closes a captured upvalue with `UCLO`
//! before reusing its register, and that boundary cannot be recovered from the
//! bytecode alone, so a register written more than once is left alone;
//! telling those apart is what [`super::scopes`] is for.

use oxc_allocator::Allocator;

use super::ext::*;
use super::nodes::*;
use crate::bytecode::DebugInfo;
use crate::bytecode::constants::{PROTO_UV_LOCAL, PROTO_UV_MASK};

// MARK: entry point

/// Gives every captured register and the upvalue that reads it one shared name.
///
/// A closure that carries debug information already knows the name of the
/// variable it captured, which is better than anything inferred here; that name
/// is what the parent is told instead.
pub fn link_upvalues<'a>(alloc: &'a Allocator, root: ArenaNode<'a>) {
    let mut ancestors = Vec::new();
    link(alloc, root, &mut ancestors);
}

/// `ancestors` holds the functions enclosing `function`, outermost first.
fn link<'a>(alloc: &'a Allocator, function: ArenaNode<'a>, ancestors: &mut Vec<ArenaNode<'a>>) {
    let debug = function_debug(function).filter(|debug| !debug.is_empty());

    for (index, target) in resolve(function, ancestors) {
        let Some(capture) = target else {
            continue;
        };
        let Capture { owner, slot, level } = capture;

        // The closure's debug information already names the variable it
        // captured, which beats anything inferred here.
        if let Some(debug) = debug {
            if let Some(name) = debug.upvalue_name(index)
                && !has_debug_info(owner)
            {
                name_register(owner, slot, name);
            }
            continue;
        }

        // The owner names its own registers, so no name here would agree with
        // it; leaving the pair alone keeps the old output.
        if has_debug_info(owner) || !holds_one_variable(owner, slot) {
            continue;
        }

        // Two enclosing functions can each capture a register of the same
        // number, so the level keeps the names apart.
        let name = alloc.alloc_str(&format!("captured{level}_{slot}"));
        name_upvalue(function, index, name);
        name_register(owner, slot, name);
    }

    ancestors.push(function);
    for child in nested_functions(function) {
        link(alloc, child, ancestors);
    }
    ancestors.pop();
}

// MARK: resolving

/// A register of an enclosing function that an upvalue captured.
#[derive(Debug, Clone, Copy)]
struct Capture<'a> {
    /// The function that owns the register.
    owner: ArenaNode<'a>,
    /// The register itself.
    slot: u32,
    /// How many functions up the owner sits, `1` being the direct parent.
    level: usize,
}

/// For every upvalue of `function`, the register of an ancestor it names.
///
/// An upvalue without [`PROTO_UV_LOCAL`] points at an upvalue its parent
/// captured in turn, so the chain is followed upwards until a register turns
/// up. A chain that runs past the outermost function names nothing this chunk
/// can see.
fn resolve<'a>(
    function: ArenaNode<'a>,
    ancestors: &[ArenaNode<'a>],
) -> Vec<(u32, Option<Capture<'a>>)> {
    let outermost = ancestors.len();
    upvalue_refs(function)
        .into_iter()
        .enumerate()
        .map(|(index, reference)| {
            let index = index as u32;
            let capture = follow(reference, index, ancestors).map(|(owner, slot, level)| Capture {
                owner,
                slot,
                level: outermost - level,
            });
            (index, capture)
        })
        .collect()
}

fn follow<'a>(
    first: u16,
    first_index: u32,
    ancestors: &[ArenaNode<'a>],
) -> Option<(ArenaNode<'a>, u32, usize)> {
    let mut reference = first;
    let mut index = first_index;
    let mut level = ancestors.len().checked_sub(1)?;

    loop {
        if reference & PROTO_UV_LOCAL != 0 {
            return Some((
                ancestors[level],
                u32::from(reference & PROTO_UV_MASK),
                level,
            ));
        }

        reference = *upvalue_refs(ancestors[level]).get(index as usize)?;
        level = level.checked_sub(1)?;
        index = u32::from(reference & PROTO_UV_MASK);
    }
}

// MARK: naming

/// Names the identifiers of `function` that read upvalue `index`.
fn name_upvalue<'a>(function: ArenaNode<'a>, index: u32, name: &'a str) {
    let found = collect(function, &mut |node| {
        node.is_identifier_and(|identifier| {
            identifier.kind == IdentifierKind::Upvalue && identifier.slot == index
        })
    });

    for node in found {
        if let Node::Identifier(identifier) = &mut *node.borrow_mut() {
            identifier.name = Some(name);
        }
    }
}

/// Turns every use of register `slot` in `owner` into a named local.
///
/// The caller has checked that at most one statement writes it, so the end
/// address can be the end of the function.
fn name_register<'a>(owner: ArenaNode<'a>, slot: u32, name: &'a str) {
    let found = collect(owner, &mut |node| {
        node.is_identifier_and(|identifier| {
            identifier.kind == IdentifierKind::Slot && identifier.slot == slot
        })
    });

    for node in found {
        if let Node::Identifier(identifier) = &mut *node.borrow_mut() {
            identifier.kind = IdentifierKind::Local;
            identifier.name = Some(name);
            identifier.local_end = Some(u32::MAX);
        }
    }
}

/// Whether register `slot` of `owner` can be named for the whole function.
///
/// A parameter counts as zero writes here, and is safe: nothing later
/// overwrites the value the closure reads. A `UCLO` closes every register at
/// or above its base, so writes on either side of one belong to different
/// variables: each segment only needs to hold one.
fn holds_one_variable(owner: ArenaNode<'_>, slot: u32) -> bool {
    segments_of(owner, slot).is_some()
}

/// One live range of a register per `UCLO` close, as the statements that write
/// it. `None` means the writes cannot be placed against the closes, or some
/// segment holds more than one write, so the register is left alone.
fn segments_of(owner: ArenaNode<'_>, slot: u32) -> Option<Vec<Vec<ArenaNode<'_>>>> {
    // Every write to the slot, with the address of the statement that holds
    // it. Statements without an address cannot be ordered against a `UCLO`,
    // so any of those means the register is left alone.
    let mut writes: Vec<(u32, ArenaNode<'_>)> = Vec::new();
    let mut stack: Vec<ArenaNode<'_>> = owner.borrow().children();
    while let Some(node) = stack.pop() {
        if node.is_function_definition() {
            continue;
        }

        let writes_here = node.is_assignment_and(|inner| {
            inner
                .destinations
                .list_contents()
                .iter()
                .any(|destination| writes_slot(*destination, slot))
        }) || node.is_numeric_for_and(|inner| writes_slot(inner.variable, slot))
            || node.is_iterator_for_and(|inner| {
                inner
                    .identifiers
                    .list_contents()
                    .iter()
                    .any(|identifier| writes_slot(*identifier, slot))
            });
        if writes_here {
            writes.push((node.borrow().addr()?, node));
        }
        stack.extend(node.borrow().children());
    }

    // Every `UCLO` that closes this slot, by address. A close applies to the
    // writes strictly after it.
    let mut closes: Vec<u32> = Vec::new();
    let mut stack: Vec<ArenaNode<'_>> = owner.borrow().children();
    while let Some(node) = stack.pop() {
        if node.is_function_definition() {
            continue;
        }
        if let Node::Block(inner) = &*node.borrow() {
            for (addr, base) in inner.uclo_closes.iter().copied() {
                if slot >= base {
                    closes.push(addr);
                }
            }
            if let Some(warp_node) = inner.warp
                && let Node::UnconditionalWarp(warp) = &*warp_node.borrow()
                && let Some(base) = warp.uclo_base
                && slot >= base
                && let Some(addr) = warp_node.borrow().addr()
            {
                closes.push(addr);
            }
        }
        stack.extend(node.borrow().children());
    }
    closes.sort_unstable();
    closes.dedup();

    // Without an address a write cannot be placed in a segment; that case
    // already returned above. No writes at all is a parameter, which is safe.
    let mut segments: Vec<Vec<ArenaNode<'_>>> = vec![Vec::new(); closes.len() + 1];
    for (addr, node) in writes {
        let segment = closes.partition_point(|close| *close < addr);
        segments[segment].push(node);
    }

    // Every segment must hold at most one write; more means the segments
    // cannot be told apart, so the register is left alone.
    if segments.iter().any(|segment| segment.len() > 1) {
        return None;
    }

    Some(segments)
}

fn writes_slot(node: ArenaNode<'_>, slot: u32) -> bool {
    node.is_identifier_and(|identifier| {
        identifier.kind == IdentifierKind::Slot && identifier.slot == slot
    })
}

// MARK: walking

/// Collects every node `keep` accepts, without entering a nested function.
fn collect<'a>(
    start: ArenaNode<'a>,
    keep: &mut impl FnMut(ArenaNode<'a>) -> bool,
) -> Vec<ArenaNode<'a>> {
    let mut found = Vec::new();
    let mut stack: Vec<ArenaNode<'a>> = start.borrow().children();

    while let Some(node) = stack.pop() {
        if node.is_function_definition() {
            continue;
        }
        if keep(node) {
            found.push(node);
        }
        stack.extend(node.borrow().children());
    }

    found
}

/// Every function defined directly inside `function`, not the ones inside those.
fn nested_functions<'a>(function: ArenaNode<'a>) -> Vec<ArenaNode<'a>> {
    let mut found = Vec::new();
    let mut stack: Vec<ArenaNode<'a>> = function.borrow().children();

    while let Some(node) = stack.pop() {
        if node.is_function_definition() {
            found.push(node);
            continue;
        }
        stack.extend(node.borrow().children());
    }

    found
}

fn upvalue_refs(function: ArenaNode<'_>) -> Vec<u16> {
    match &*function.borrow() {
        Node::FunctionDefinition(inner) => inner.upvalues.to_vec(),
        _ => Vec::new(),
    }
}

fn function_debug<'a>(function: ArenaNode<'a>) -> Option<&'a DebugInfo<'a>> {
    match &*function.borrow() {
        Node::FunctionDefinition(inner) => Some(inner.debug),
        _ => None,
    }
}

fn has_debug_info(function: ArenaNode<'_>) -> bool {
    function_debug(function).is_some_and(|debug| !debug.is_empty())
}
