//! What became of one dump, and how the run refers to it.

use std::path::PathBuf;

/// What happened to one dump.
#[derive(Debug)]
pub struct Outcome {
    /// Dump this is about.
    pub input: PathBuf,
    /// How the progress names this dump.
    ///
    /// A dump that was written is named by where its source went, below the
    /// output root, which is the name that tells two dumps apart. One that
    /// failed has no output path, so it is named by where it was read from,
    /// below the input root: a dump path is long, and what a reader wants to
    /// see go by is the part of it the run was pointed at.
    pub shown: String,
    /// What became of the dump.
    pub result: Done,
}

/// What became of one dump.
#[derive(Debug)]
pub enum Done {
    /// It was decompiled and written.
    Written(Written),
    /// Its source was already there and as old as the dump, so it was left
    /// alone: nothing was read from it and nothing was written for it.
    Skipped(PathBuf),
    /// It was not written, with the reason why.
    Failed(String),
}

/// A dump that was written.
#[derive(Debug)]
pub struct Written {
    /// Path the source was written to.
    pub target: PathBuf,
    /// Whether the chunk name, rather than the input location, chose it.
    pub from_module: bool,
    /// Whether the chunk had to be given up on in part.
    pub recovered: bool,
}
