//! The command line tool.
//!
//! The tool is a thin driver around the library: it works out where every
//! output goes, decompiles the dumps on a thread pool, and reports what
//! happened. Nothing here is meant to be used from the library.
//!
//! Each module answers one question a run asks:
//!
//! * [`args`] — what the command line said, and the options it stands for.
//! * [`paths`] — which of the three shapes a run has, and the paths it uses.
//! * [`output`] — where the source of one dump goes, and whether it is current.
//! * [`walk`] — the passes over a directory: the input for dumps, the output
//!   for sources that no longer belong.
//! * [`dump`] — reading one dump, decompiling it, writing its source.
//! * [`outcome`] — what became of one dump.
//! * [`run`] — the run as a whole, with [`progress`] saying where it got to.
//! * [`summary`] — what the run did, and what it says about it.
//!
//! [`allocator`] is the arena a dump is decompiled in, one per worker thread.

pub mod allocator;
pub mod args;
pub mod dump;
pub mod outcome;
pub mod output;
pub mod path;
pub mod paths;
pub mod progress;
pub mod run;
pub mod summary;
pub mod walk;

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// A failure that stops the whole run.
#[derive(Debug, Error)]
pub enum Error {
    /// The command line does not describe a run that can be made.
    #[error("{0}")]
    Layout(String),

    /// A path could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// Path that was being used.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },

    /// The input directory could not be walked.
    #[error("cannot walk {path}: {source}")]
    Walk {
        /// Directory that was being walked.
        path: PathBuf,
        /// What went wrong.
        source: walkdir::Error,
    },

    /// A run with a single dump could not handle it.
    ///
    /// A run over a directory does not fail this way: a dump it cannot handle is
    /// counted and left out, with its [`DumpError`] in the report.
    #[error("{path}: {cause}")]
    Failed {
        /// Dump that could not be handled.
        path: PathBuf,
        /// What went wrong.
        cause: DumpError,
    },

    /// The source could not be written to stdout.
    #[error("cannot write to stdout: {0}")]
    Stdout(io::Error),

    /// The progress or the report could not be written to stderr.
    #[error("cannot write to stderr: {0}")]
    Stderr(io::Error),
}

/// What went wrong with one dump.
///
/// A dump that cannot be handled does not stop a run over a directory: it is
/// left out and counted, so that one bad file in a tree of thousands does not
/// hide the rest.
#[derive(Debug, Error)]
pub enum DumpError {
    /// The dump could not be read.
    #[error("cannot read the dump: {0}")]
    Read(#[source] io::Error),

    /// The dump could not be decompiled.
    #[error("{0}")]
    Decompile(#[source] luajit_ripper::Error),

    /// The output path could not be prepared or written.
    #[error("{path}: {source}")]
    Write {
        /// Path that was being written.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
}

impl DumpError {
    /// A write that failed at `path`.
    pub fn write(path: impl Into<PathBuf>, source: io::Error) -> DumpError {
        DumpError::Write {
            path: path.into(),
            source,
        }
    }
}
