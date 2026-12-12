//! What a run reads and writes, worked out from the command line.
//!
//! The rules are deliberately strict, so that a typo in a path fails right away
//! instead of scattering files somewhere unexpected:
//!
//! * A single file input either goes to stdout or to a single file. An output
//!   that is a directory, or whose parent does not exist, is refused: folders
//!   are never created for a single file.
//! * A directory input needs an output directory. One is created when it is
//!   missing, but only when its parent already exists, so the tool never
//!   invents a chain of folders. Everything below the output directory is fair
//!   game and is created as needed.
//!
//! Where a single dump's source goes is [`output`](crate::cli::output)'s
//! question; this module only decides which of the three shapes a run has.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::cli::Error;
use crate::cli::output::Tree;

/// Extension of the dumps this tool reads.
pub const DUMP_EXTENSION: &str = "ljbc";
/// Extension given to the decompiled output.
pub const SOURCE_EXTENSION: &str = "lua";

// MARK: job

/// What the command line asks of a run.
///
/// These are the options that decide where a run reads from and writes to, and
/// what it does to what it finds there. They are kept together so that
/// [`resolve`] takes one argument rather than a row of booleans that grows
/// every time one is added.
#[derive(Debug, Clone, Copy, Default)]
pub struct Layout {
    /// Whether output paths are taken from the module path in the dump header
    /// instead of from the location of the input file.
    pub module_structure: bool,
    /// Whether a dump whose source is already there and as old as the dump is
    /// left alone instead of being decompiled again.
    pub incremental: bool,
    /// Whether outputs below the root that this run did not produce are removed.
    pub delete: bool,
}

impl Layout {
    /// The options that only make sense over a directory, in the order the
    /// first one given is reported.
    fn tree_only(&self) -> impl Iterator<Item = &'static str> {
        [
            self.module_structure.then_some("--module-structure"),
            self.incremental.then_some("--incremental"),
            self.delete.then_some("--delete"),
        ]
        .into_iter()
        .flatten()
    }
}

/// A resolved command line: one input and where its output goes.
#[derive(Debug)]
pub struct Job {
    /// The dump file or directory given on the command line.
    pub input: PathBuf,
    /// Where the source is written.
    pub sink: Sink,
}

/// Where the decompiled source is written.
#[derive(Debug)]
pub enum Sink {
    /// The source goes to stdout, which only a single file may do.
    Stdout,
    /// The source of the one input file goes to this path.
    File(PathBuf),
    /// Every dump below the input directory is written below a directory.
    Tree(Tree),
}

// MARK: resolving paths

/// Works out where a run reads from and writes to.
///
/// This creates the output directory when it needs one, and reports a path that
/// cannot be used without touching the filesystem.
pub fn resolve(input: &Path, output: Option<&Path>, layout: &Layout) -> Result<Job, Error> {
    let metadata = fs::metadata(input).map_err(|source| io_error(input, source))?;

    if metadata.is_dir() {
        resolve_tree(input, output, layout)
    } else {
        resolve_single(input, output, layout)
    }
}

/// Resolves a run over every dump below a directory.
fn resolve_tree(input: &Path, output: Option<&Path>, layout: &Layout) -> Result<Job, Error> {
    let Some(output) = output else {
        return Err(Error::Layout(format!(
            "--input {} is a directory, so --output is required",
            input.display()
        )));
    };

    let root = prepare_root(output)?;

    // The output root is compared with the input before anything is read: a
    // run that would delete from where it reads is one to refuse, not one to
    // start and find out about halfway.
    if layout.delete {
        refuse_deleting_input(input, &root)?;
    }

    Ok(Job {
        input: input.to_path_buf(),
        sink: Sink::Tree(Tree {
            root,
            layout: *layout,
        }),
    })
}

/// Resolves a run over one dump, which goes to stdout or to one file.
fn resolve_single(input: &Path, output: Option<&Path>, layout: &Layout) -> Result<Job, Error> {
    // A single input is one output, written whether or not it was there
    // before: there is no tree to be incremental about, and none to walk for
    // outputs that no longer belong.
    if let Some(option) = layout.tree_only().next() {
        return Err(Error::Layout(format!(
            "{option} needs a directory as --input"
        )));
    }

    let Some(output) = output else {
        return Ok(Job {
            input: input.to_path_buf(),
            sink: Sink::Stdout,
        });
    };

    // A single input is one output. Accepting a directory here would mean
    // deciding a file name for it, and there is no name to decide on.
    if output.is_dir() {
        return Err(Error::Layout(format!(
            "--input {} is a single file, so --output {} must be a file too, \
             or be left out to write to stdout",
            input.display(),
            output.display()
        )));
    }

    // The parent has to be there already: a file output is not a reason to
    // start making directories.
    let parent = parent_of(output);
    if !parent.is_dir() {
        return Err(Error::Layout(format!(
            "the directory {} of --output {} does not exist",
            parent.display(),
            output.display()
        )));
    }

    Ok(Job {
        input: input.to_path_buf(),
        sink: Sink::File(output.to_path_buf()),
    })
}

/// Checks the output directory of a tree, creating it when it is missing.
fn prepare_root(output: &Path) -> Result<PathBuf, Error> {
    match fs::metadata(output) {
        Ok(metadata) if metadata.is_dir() => Ok(output.to_path_buf()),
        Ok(_) => Err(Error::Layout(format!(
            "--output {} is not a directory",
            output.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Exactly one level is created. `create_dir_all` would also make
            // the parents, which would turn a typo in a long path into a brand
            // new tree of directories.
            let parent = parent_of(output);
            if !parent.is_dir() {
                return Err(Error::Layout(format!(
                    "the directory {} of --output {} does not exist, and it is not created \
                     for you: make it first, or point --output one level deeper",
                    parent.display(),
                    output.display()
                )));
            }
            fs::create_dir(output).map_err(|source| io_error(output, source))?;
            Ok(output.to_path_buf())
        }
        Err(source) => Err(io_error(output, source)),
    }
}

/// Refuses a run that would delete from the directory it reads from.
///
/// `--delete` removes what the output root holds and the run did not produce,
/// so an output root that is the input directory, or that holds it, is one where
/// the walk could reach a dump the run has not read yet or a source it did not
/// write. A directory of dumps usually has no `.lua` files to lose, but that is
/// a fact about one tree rather than a rule, so the shape is refused rather than
/// trusted.
///
/// Both paths are resolved to their real form before being compared, so a link
/// that points one at the other is seen for what it is. Both are known to exist
/// by the time this runs: the input was just read, and the output root was
/// created if it was missing.
fn refuse_deleting_input(input: &Path, root: &Path) -> Result<(), Error> {
    let real_input = fs::canonicalize(input).map_err(|source| io_error(input, source))?;
    let real_root = fs::canonicalize(root).map_err(|source| io_error(root, source))?;

    if real_input == real_root || real_input.starts_with(&real_root) {
        return Err(Error::Layout(format!(
            "--output {} is --input {} or holds it, so --delete would delete from \
             where the run reads",
            root.display(),
            input.display()
        )));
    }
    Ok(())
}

// MARK: helpers

/// The directory a path lives in, with an empty path standing for `.`.
pub(crate) fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

pub(crate) fn io_error(path: &Path, source: io::Error) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source,
    }
}
