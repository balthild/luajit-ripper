//! Tests for the recovery mode of the unwarper.
//!
//! Not every control flow graph can be turned back into statements. The strict
//! mode reports the first region it cannot structure; the recovering mode marks
//! that region and carries on, so that the rest of the function is still
//! written. These tests pin both halves of that contract.

mod support;

use luajit_ripper::ast::ext::*;
use luajit_ripper::ast::nodes::*;
use luajit_ripper::bytecode::DebugInfo;
use luajit_ripper::lua::writer;
use oxc_allocator::ArenaVec;

/// Builds a function definition holding `contents`.
fn function(contents: Vec<ArenaNode<'static>>) -> ArenaNode<'static> {
    let alloc = support::arena();
    ArenaNode::new_function_definition(
        alloc,
        FunctionDefinition {
            arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
            statements: ArenaNode::new_statements(alloc, contents),
            upvalues: ArenaVec::new_in(&alloc),
            debug: alloc.alloc(DebugInfo::new_in(alloc)),
            instruction_count: 0,
            meta: Meta::default(),
        },
    )
}

/// An assignment of `value` to the local `name`.
fn assignment(name: &str, value: i32) -> ArenaNode<'static> {
    let alloc = support::arena();

    let destination = ArenaNode::new_identifier(
        alloc,
        Identifier::new(alloc, IdentifierKind::Local, 0, Meta::default()),
    );
    if let Node::Identifier(inner) = &mut *destination.borrow_mut() {
        inner.name = Some(alloc.alloc_str(name));
    }

    let source = ArenaNode::new_constant(
        alloc,
        Constant {
            value: ConstantValue::Integer(value),
            meta: Meta::default(),
        },
    );

    ArenaNode::new_assignment(
        alloc,
        Assignment {
            expressions: ArenaNode::new_expressions(alloc, vec![source]),
            destinations: ArenaNode::new_variables(alloc, vec![destination]),
            kind: AssignmentKind::Normal,
            meta: Meta::default(),
        },
    )
}

/// Renders a function definition with the default options.
fn render(function: ArenaNode<'static>) -> String {
    writer::write_function(function, &writer::Options::default()).expect("renderable")
}

#[test]
fn a_marked_statement_is_pointed_out_in_the_output() {
    let statement = assignment("a", 1);
    let root = function(vec![statement]);

    assert!(!statement.has_error(), "nothing has been marked yet");
    let clean = render(root);
    assert!(
        !clean.contains("Decompilation error"),
        "an unmarked function must not carry the comment: {clean}"
    );

    statement.borrow_mut().mark_error();
    assert!(statement.has_error(), "the mark has to stick");

    let marked = render(root);
    assert!(
        marked.contains("-- Decompilation error in this vicinity:"),
        "the mark has to reach the output: {marked}"
    );
    assert!(
        marked.contains("a = 1"),
        "the statement itself is still written: {marked}"
    );
}

#[test]
fn a_marker_survives_a_deep_clone() {
    // The passes copy subtrees when they have to place one in two spots, and a
    // mark on the original has to come along, or the loss it records would be
    // reported in only one of the two places.
    let statement = assignment("a", 1);
    statement.borrow_mut().mark_error();

    let copy = statement.deep_clone(support::arena());
    assert!(copy.has_error(), "the copy carries the mark");
    assert_ne!(statement, copy, "the clone is a node of its own");
}

#[test]
fn marking_a_list_or_a_primitive_is_harmless() {
    // List nodes and `Primitive` have nowhere to keep a mark; asking for one
    // must not panic.
    let list = ArenaNode::new_statements(support::arena(), Vec::new());
    let primitive = ArenaNode::new_primitive(support::arena(), PrimitiveKind::Nil);

    assert!(!list.has_error());
    list.borrow_mut().mark_error();
    assert!(!list.has_error());

    primitive.borrow_mut().mark_error();
    assert!(!primitive.has_error());
}

#[test]
fn a_cloned_graph_jumps_within_itself() {
    // A warp target is not a child, so a copy that only walks children would
    // keep jumping into the graph it came from. That graph is rewritten by the
    // passes, so a copy left pointing into it would be changed under its feet.
    let alloc = support::arena();
    let block = |index: u32, address: u32| {
        ArenaNode::new_block(alloc, Block::new(alloc, index, address, address))
    };

    let first = block(0, 1);
    let second = block(1, 3);
    first.borrow_mut().block_set_flow_to(alloc, second);

    let list = ArenaNode::new_statements(alloc, vec![first, second]);
    let copy = list.deep_clone(alloc);

    let copied = copy.list_contents();
    let target = copied[0]
        .block_warp()
        .and_then(|warp| warp.warp_target_or_end());

    let copied_second = target.expect("the copy keeps the jump");
    assert_eq!(
        copied_second, copied[1],
        "the copy jumps to the block it was copied with"
    );
    assert_ne!(
        copied_second, second,
        "the copy must jump to a copy, not into the original graph"
    );
}

#[test]
fn deep_clone_copies_if_elseifs() {
    let alloc = support::arena();
    let condition = ArenaNode::new_primitive(alloc, PrimitiveKind::True);
    let then_block = ArenaNode::new_statements(alloc, vec![assignment("a", 1)]);
    let elseif_condition = ArenaNode::new_primitive(alloc, PrimitiveKind::False);
    let elseif_then = ArenaNode::new_statements(alloc, vec![assignment("b", 2)]);
    let elseif = ArenaNode::new_elseif(
        alloc,
        ElseIf {
            expression: elseif_condition,
            then_block: elseif_then,
            meta: Meta::default(),
        },
    );
    let else_block = ArenaNode::new_statements(alloc, Vec::new());

    let if_node = ArenaNode::new_if(
        alloc,
        If {
            expression: condition,
            then_block,
            elseifs: ArenaVec::from_iter_in([elseif], &alloc),
            else_block,
            meta: Meta::default(),
        },
    );

    let copy = if_node.deep_clone(alloc);
    let copied_elseif = match &*copy.borrow() {
        Node::If(inner) => {
            assert_eq!(inner.elseifs.len(), 1);
            inner.elseifs[0]
        }
        other => panic!("expected an if node, got {}", other.kind()),
    };

    assert_ne!(copied_elseif, elseif, "the ElseIf branch itself is cloned");
    match &*copied_elseif.borrow() {
        Node::ElseIf(inner) => {
            assert_ne!(inner.expression, elseif_condition);
            assert_ne!(inner.then_block, elseif_then);
        }
        other => panic!("expected an elseif node, got {}", other.kind()),
    }

    copied_elseif.borrow_mut().mark_error();
    assert!(
        !elseif.has_error(),
        "mutating the clone leaves the original untouched"
    );
}

#[test]
fn deep_clone_preserves_external_warp_targets() {
    let alloc = support::arena();
    let inside = ArenaNode::new_block(alloc, Block::new(alloc, 0, 1, 1));
    let outside = ArenaNode::new_block(alloc, Block::new(alloc, 1, 3, 3));
    inside.borrow_mut().block_set_flow_to(alloc, outside);

    let copy = inside.deep_clone(alloc);
    let target = copy.block_warp().and_then(|warp| warp.warp_target_or_end());

    assert_eq!(
        target,
        Some(outside),
        "uncopied external warp targets must remain intact"
    );
}

#[test]
fn replace_child_replaces_if_elseif() {
    let alloc = support::arena();
    let old_elseif = ArenaNode::new_elseif(
        alloc,
        ElseIf {
            expression: ArenaNode::new_primitive(alloc, PrimitiveKind::True),
            then_block: ArenaNode::new_statements(alloc, Vec::new()),
            meta: Meta::default(),
        },
    );
    let new_elseif = ArenaNode::new_elseif(
        alloc,
        ElseIf {
            expression: ArenaNode::new_primitive(alloc, PrimitiveKind::False),
            then_block: ArenaNode::new_statements(alloc, Vec::new()),
            meta: Meta::default(),
        },
    );

    let if_node = ArenaNode::new_if(
        alloc,
        If {
            expression: ArenaNode::new_primitive(alloc, PrimitiveKind::True),
            then_block: ArenaNode::new_statements(alloc, Vec::new()),
            elseifs: ArenaVec::from_iter_in([old_elseif], &alloc),
            else_block: ArenaNode::new_statements(alloc, Vec::new()),
            meta: Meta::default(),
        },
    );

    assert!(if_node.borrow_mut().replace_child(old_elseif, new_elseif));
    match &*if_node.borrow() {
        Node::If(inner) => assert_eq!(&inner.elseifs[..], &[new_elseif]),
        other => panic!("expected an if node, got {}", other.kind()),
    }
}
