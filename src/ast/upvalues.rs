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
use super::traverse::Visitor;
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
                name_register(owner, slot, &[(0, name)]);
            }
            continue;
        }

        // The owner names its own registers, so no name here would agree with
        // it; leaving the pair alone keeps the old output.
        if has_debug_info(owner) {
            continue;
        }
        let Some(segments) = segments_of(owner, slot) else {
            continue;
        };
        if segments.is_empty() {
            continue;
        }

        // Every segment gets its own name, so that reuses of one register do
        // not share one. The closure itself takes the name of the segment it
        // is created in.
        let created = creation_addr(owner, function);
        let mut names: Vec<(u32, &'a str)> = Vec::new();
        let mut closure_segment = 0usize;
        for (segment_index, segment) in segments.iter().enumerate() {
            let name = alloc.alloc_str(&format!("captured{level}_{slot}_{segment_index}"));
            // The write address, or the segment start when the segment holds
            // no write of its own (a parameter, or a segment only read from).
            let write = segment
                .writes
                .iter()
                .filter_map(|node| node.borrow().addr())
                .min()
                .unwrap_or(segment.start);
            names.push((write, name));
            if created.is_some_and(|addr| addr >= segment.start && addr < segment.end) {
                closure_segment = segment_index;
            }
        }
        names.sort_by_key(|(addr, _)| *addr);
        name_upvalue(function, index, names[closure_segment].1);
        name_register(owner, slot, &names);
    }

    ancestors.push(function);
    for child in nested_functions(function) {
        link(alloc, child, ancestors);
    }
    ancestors.pop();
}

/// The address of the statement that creates `child` inside `owner`, if one
/// holds it.
///
/// A closure is created by an `FNEW` instruction, which builds a function
/// definition inline: the assignment that holds the new function is where
/// the closure starts capturing. Its address decides which live range of a
/// reused register the closure sees.
fn creation_addr<'a>(owner: ArenaNode<'a>, child: ArenaNode<'a>) -> Option<u32> {
    let mut stack: Vec<ArenaNode<'_>> = owner.borrow().children();
    while let Some(node) = stack.pop() {
        if node.is_function_definition() {
            if node.same_as(child) {
                // The creation itself has no address of its own; the caller
                // treats a missing one as the earliest code.
                return None;
            }
            continue;
        }
        if node.is_assignment() {
            let mut inner: Vec<ArenaNode<'_>> = vec![node];
            while let Some(current) = inner.pop() {
                if current.same_as(child) {
                    return node.borrow().addr();
                }
                inner.extend(current.borrow().children());
            }
        }
        stack.extend(node.borrow().children());
    }
    None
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

/// Turns the uses of register `slot` in `owner` into named locals.
///
/// `names` pairs each segment's first write address with its name. A
/// reference belongs to the segment holding the write it reads: the closest
/// write at or before it. Without an address, or without any write before
/// it, there is nothing to name it after, so it is left alone.
fn name_register<'a>(owner: ArenaNode<'a>, slot: u32, names: &[(u32, &'a str)]) {
    struct Namer<'a> {
        slot: u32,
        names: Vec<(u32, &'a str)>,
        path: Vec<ArenaNode<'a>>,
    }
    impl<'a> Visitor<'a> for Namer<'a> {
        fn visit(&mut self, node: ArenaNode<'a>) -> bool {
            // The owner itself is entered, but nested functions are not:
            // their registers belong to a different scope.
            let nested = node.is_function_definition() && !self.path.is_empty();
            self.path.push(node);
            if nested {
                self.path.pop();
                return false;
            }
            if node.is_identifier_and(|identifier| {
                identifier.kind == IdentifierKind::Slot && identifier.slot == self.slot
            }) {
                // The nearest addressed ancestor owns this reference: a bare
                // identifier carries no address of its own.
                let addr = self
                    .path
                    .iter()
                    .rev()
                    .filter_map(|ancestor| ancestor.borrow().addr())
                    .next();
                // A read belongs to the segment holding the write it reads:
                // the closest write at or before it. Without an address, or
                // without any write before it, there is nothing to name it
                // after, so it is left alone.
                if let Some(addr) = addr {
                    let segment = self
                        .names
                        .iter()
                        .rfind(|(write, _)| *write <= addr)
                        .map(|(_, name)| *name);
                    if let Some(name) = segment
                        && let Node::Identifier(identifier) = &mut *node.borrow_mut()
                    {
                        identifier.kind = IdentifierKind::Local;
                        identifier.name = Some(name);
                        identifier.local_end = Some(u32::MAX);
                    }
                }
            }
            true
        }
        fn leave(&mut self, node: ArenaNode<'a>) {
            let _ = self.path.pop();
            let _ = node;
        }
    }

    let names = names.to_vec();
    owner.traverse(&mut Namer {
        slot,
        names,
        path: Vec::new(),
    });
}

/// Whether register `slot` of `owner` can be named.
///
/// A `UCLO` closes every register at or above its base, so writes on either
/// side of one belong to different variables. Each segment must hold at most
/// one write, and the caller names every segment of its own.
fn holds_one_variable(owner: ArenaNode<'_>, slot: u32) -> bool {
    segments_of(owner, slot).is_some()
}

/// One live range of a register, cut at the `UCLO`s that close it.
///
/// `start` is the first address the segment covers (the close that opens it,
/// or `0` for the first one); `end` is the first address past it (the next
/// close, or `u32::MAX` for the last one). `None` means the writes cannot be
/// placed against the closes, or some segment holds more than one write, so
/// the register is left alone.
struct Segment<'a> {
    writes: Vec<ArenaNode<'a>>,
    start: u32,
    end: u32,
}

fn segments_of(owner: ArenaNode<'_>, slot: u32) -> Option<Vec<Segment<'_>>> {
    let probe = std::env::var("LJR_SEGDUMP2").is_ok();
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
    // A single write needs no splitting: the whole function is one segment.
    if writes.len() <= 1 {
        if probe {
            std::fs::write(
                "/tmp/segdump3.txt",
                format!("fast-path writes={} slot{slot}\n", writes.len()),
            )
            .ok();
        }
        let mut segment = Segment {
            writes: Vec::new(),
            start: 0,
            end: u32::MAX,
        };
        for (_, node) in writes {
            segment.writes.push(node);
        }
        return Some(vec![segment]);
    }
    let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(closes.len() + 1);
    let mut start = 0u32;
    for close in &closes {
        ranges.push((start, *close));
        start = *close;
    }
    ranges.push((start, u32::MAX));

    let mut segments: Vec<Segment<'_>> = ranges
        .into_iter()
        .map(|(start, end)| Segment {
            writes: Vec::new(),
            start,
            end,
        })
        .collect();
    for (addr, node) in writes {
        let segment = closes.partition_point(|close| *close < addr);
        segments[segment].writes.push(node);
    }

    // Every segment must hold at most one write; more means the segments
    // cannot be told apart, so the register is left alone.
    if segments.iter().any(|segment| segment.writes.len() > 1) {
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
