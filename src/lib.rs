#![forbid(unsafe_code)]
#![deny(missing_docs)]

//! A LuaJIT 2.1 bytecode decompiler.
//!
//! The crate turns a raw LuaJIT bytecode dump into readable Lua source. It is
//! organised as a pipeline of independent stages, each of which is usable on
//! its own:
//!
//! * [`bytecode`] parses the binary dump into prototypes, instructions and
//!   constants.
//! * [`listing`] renders the parsed dump as a disassembly that matches
//!   `luajit -bl`.
//! * the AST stages build a control flow graph out of the instructions and then
//!   rewrite it back into structured statements.
//! * the Lua writer renders the structured AST as source text.
//!
//! The high level entry point is `decompile`, which runs the whole pipeline.
//!
//! # Limitations
//!
//! Rebuilding source from bytecode is not always possible, because a jump
//! target does not record which construct produced it. Two shapes of input are
//! known to fall outside what the passes can recover:
//!
//! * A branch whose two arms only meet again through a chain of empty jumps
//!   cannot be told from straight line code. [`Options::on_function_error`]
//!   decides what happens: the chunk fails, or the region is written as the
//!   statements it holds and the function is opened with a call that raises.
//!   The recovered code is usually right, but a branch that could not be told
//!   apart loses the arm that was not taken.
//! * A few control flow graphs are reconstructed into statements that Lua will
//!   not parse, such as a `return` that ends up in front of the statements that
//!   follow it. Nothing detects this case, so the result has to be compiled to
//!   be sure of it.
//!
//! Both are inherited from the original decompiler; they are not specific to
//! one version of the bytecode.

mod error;

pub mod bytecode;
pub mod listing;

#[doc(hidden)]
pub mod ast;

#[doc(hidden)]
pub mod lua;

use oxc_allocator::Allocator;

use crate::ast::ext::*;
use crate::ast::nodes::{ArenaNode, Node};
use crate::ast::unwarper::Recovery;
pub use crate::error::{Error, Result};
pub use crate::lua::writer::{BitOpStyle, Indent};

/// What to do when a function cannot be decompiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnFunctionError {
    /// Stop and report the error.
    #[default]
    Fail,
    /// Keep whatever was recovered and carry on with the rest of the chunk.
    ///
    /// A function that had to be given up on is opened with an
    /// `error("Decompilation incomplete")` call, followed by what was
    /// recovered; one that could not be finished at all becomes
    /// `error("Decompilation failed")`.
    Mark,
}

/// How a chunk is decompiled.
#[derive(Debug, Clone)]
pub struct Options {
    /// How the output is indented.
    pub indent: Indent,
    /// How bit operations are written.
    pub bitop_style: BitOpStyle,
    /// What to do when one function cannot be decompiled.
    pub on_function_error: OnFunctionError,
    /// Whether registers that could not be named carry the ids of the
    /// definitions they may refer to.
    pub show_slot_ids: bool,
    /// Whether to write `t.f = function(self) end` as `function t:f() end`.
    pub function_definition_sugar: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            indent: Indent::Tabs,
            bitop_style: Default::default(),
            on_function_error: Default::default(),
            show_slot_ids: false,
            function_definition_sugar: false,
        }
    }
}

/// Output of decompiling a LuaJIT bytecode dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decompiled {
    /// The decompiled Lua source.
    pub source: String,
    /// The chunk name recorded in the dump header, if present.
    pub chunk_name: Option<String>,
    /// Whether any function in the chunk had to be recovered or marked failed.
    pub recovered: bool,
}

/// Decompiles a raw LuaJIT bytecode dump into Lua source.
///
/// The result is a complete chunk: running it defines everything the original
/// dump did. A function that cannot be decompiled is reported through
/// [`Options::on_function_error`].
///
/// The whole decompilation is built in one arena, which is released in one go
/// when this function returns.
pub fn decompile(data: &[u8], options: &Options) -> Result<String> {
    let alloc = Allocator::new();
    decompile_in(&alloc, data, options).map(|decompiled| decompiled.source)
}

/// Decompiles a raw LuaJIT bytecode dump using a caller-owned arena.
///
/// This is the arena-reusing counterpart of [`decompile`], returning the chunk
/// name and recovery status alongside the rendered source so callers such as
/// batch drivers can inspect them without touching internal AST APIs.
pub fn decompile_in(alloc: &Allocator, data: &[u8], options: &Options) -> Result<Decompiled> {
    let chunk = bytecode::parse(alloc, data)?;
    let chunk_name = chunk.header.name.map(str::to_owned);
    let root = ast::builder::build(alloc, &chunk)?;
    let source = decompile_ast(alloc, root, options)?;
    let recovered = root.iter_nodes().any(|node| node.has_recovery());
    Ok(Decompiled {
        source,
        chunk_name,
        recovered,
    })
}

/// Decompiles an AST that the builder has already produced.
///
/// The AST has to live in `alloc`, because the passes allocate new nodes in it.
#[doc(hidden)]
pub fn decompile_ast<'a>(
    alloc: &'a Allocator,
    root: ArenaNode<'a>,
    options: &Options,
) -> Result<String> {
    ast::mutator::pre_pass(alloc, root);

    ast::locals::mark_locals(root, false);

    // A captured register has to be a variable before the temporary registers
    // are folded away, or folding would take it along with them. Nothing needs
    // naming for a dump that says what lives where, so this is a no-op then.
    ast::upvalues::link_upvalues(alloc, root);

    ast::slotworks::eliminate_temporary(
        alloc,
        root,
        ast::slotworks::Options {
            identify_slots: true,
            ..Default::default()
        },
    )?;

    unwarp_chunk(alloc, root, options)?;

    ast::locals::mark_local_definitions(alloc, root);

    ast::mutator::primary_pass(alloc, root);

    ast::locals::mark_locals(root, true);
    ast::locals::mark_local_definitions(alloc, root);

    let writer_options = lua::writer::Options {
        indent: options.indent,
        bitop_style: options.bitop_style,
        show_slot_ids: options.show_slot_ids,
        function_definition_sugar: options.function_definition_sugar,
        ..Default::default()
    };

    lua::writer::write_function(alloc, root, &writer_options)
}

/// Rebuilds the control flow of every function of a chunk.
///
/// Each function is done on its own, so that a function that cannot be
/// decompiled does not take the rest of the chunk down with it.
fn unwarp_chunk<'a>(alloc: &'a Allocator, root: ArenaNode<'a>, options: &Options) -> Result<()> {
    // The nested functions come first, so that a function is finished before
    // the one that contains it is looked at.
    let mut functions = root.functions();
    functions.reverse();

    // Recovering is asked for when the caller wants the chunk to come out
    // whole: a function that cannot be structured is then written as far as it
    // got instead of being reported.
    let recovery = match options.on_function_error {
        OnFunctionError::Fail => Recovery::Off,
        OnFunctionError::Mark => Recovery::On,
    };

    for function in functions {
        // A pass that gives up on a region is handled inside `unwarp`, which
        // opens the function with a call that raises. What reaches here is only
        // a function whose tree could not be flattened at all, and that one has
        // no recovered code left to keep.
        if let Err(error) = ast::unwarper::unwarp(alloc, function, recovery) {
            match options.on_function_error {
                OnFunctionError::Fail => return Err(error),
                OnFunctionError::Mark => mark_function_failed(alloc, function),
            }
        }
    }

    Ok(())
}

/// Replaces the body of a function with a call that reports the failure.
fn mark_function_failed<'a>(alloc: &'a Allocator, function: ArenaNode<'a>) {
    let call = ast::helpers::new_error_call(alloc, ast::helpers::FAILED_MESSAGE);

    // The function is marked as well as emptied: what it says is written out,
    // so nothing that reads the source can tell it apart from a function that
    // was decompiled. `has_recovery` is what tells a caller the chunk it just
    // got back is only partly decompiled.
    function.mark_failure();

    if let Node::FunctionDefinition(inner) = &mut *function.borrow_mut() {
        inner
            .statements
            .borrow_mut()
            .list_set_contents(alloc, [call]);
    }
}
