//! Reading a dump and decompiling it.

use std::fs;
use std::path::Path;

use luajit_ripper::ast::nodes::ArenaNode;
use luajit_ripper::{Options, ast, bytecode, decompile_ast};

use crate::cli::DumpError;
use crate::cli::allocator::with_allocator;

/// A dump that was decompiled.
pub struct Decompiled {
    /// The source of the chunk.
    pub source: String,
    /// The name the chunk was compiled from, when the dump records one.
    pub name: Option<String>,
    /// Whether any part of the chunk had to be given up on.
    ///
    /// This is what tells a chunk that came out whole from one that only came
    /// out in part; only `--mark-errors` lets a chunk come out the second way.
    pub recovered: bool,
}

/// Reads a dump and decompiles it.
///
/// The allocator is the calling thread's, and is handed back empty: everything
/// that has to outlive the call is copied out first, the walk over the chunk
/// being the last thing done while the nodes are still there.
pub fn decompile(file: &Path, options: &Options) -> Result<Decompiled, DumpError> {
    let data = fs::read(file).map_err(DumpError::Read)?;
    with_allocator(|alloc| {
        let chunk = bytecode::parse(alloc, &data).map_err(DumpError::Decompile)?;
        // The chunk name is the module path of the dump, and it is what
        // `--module-structure` turns into the path below the output root.
        let name = chunk.header.name.map(str::to_owned);
        let root = ast::builder::build(alloc, &chunk).map_err(DumpError::Decompile)?;
        let source = decompile_ast(alloc, root, options).map_err(DumpError::Decompile)?;
        Ok(Decompiled {
            source,
            name,
            recovered: has_recovery(root),
        })
    })
}

/// The name of the chunk in `file`, read from the header alone.
///
/// `--module-structure` names the output after the module path in the dump, so
/// deciding whether a dump is already decompiled means knowing its name first —
/// and reading the whole dump to find it out would defeat the point of skipping
/// it. Only the header is parsed here, and only for that question.
///
/// A header that cannot be read gives no name: the dump is not skipped, and the
/// decompile that follows is what fails and says why.
pub fn chunk_name(file: &Path) -> Option<String> {
    let data = fs::read(file).ok()?;
    with_allocator(|alloc| {
        let mut reader = bytecode::Reader::new(&data);
        let header = bytecode::header::read(alloc, &mut reader).ok()?;
        header.name.map(str::to_owned)
    })
}

/// Whether any node of the chunk was given up on, wholly or in part.
fn has_recovery(root: ArenaNode<'_>) -> bool {
    use luajit_ripper::ast::ext::*;

    root.iter_nodes().any(|node| node.has_recovery())
}
