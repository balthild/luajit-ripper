//! The passes over a directory: the input for dumps, the output for sources.
//!
//! Both walks go through [`WalkDir`], and neither follows symbolic links, so a
//! link pointing back up a tree cannot make either of them loop.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use luajit_ripper::path::PathExt;
use walkdir::WalkDir;

use crate::cli::Error;
use crate::cli::paths::{DUMP_EXTENSION, SOURCE_EXTENSION};

// MARK: input

/// Every dump below `input`, in path order.
pub fn dumps(input: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut files = Vec::new();
    for entry in WalkDir::new(input).follow_links(false) {
        let entry = entry.map_err(|source| Error::Walk {
            path: input.to_path_buf(),
            source,
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().has_extension(DUMP_EXTENSION) {
            files.push(entry.into_path());
        }
    }
    files.sort();
    Ok(files)
}

// MARK: output

/// Removes the `.lua` outputs below `root` that are not in `keep`.
///
/// This is what `--delete` asks for: the output tree is meant to hold what the
/// run produced and nothing else, so a source no dump produced is a leftover of
/// an earlier run, or of a dump that is gone. Only files are candidates, and
/// only ones named [`SOURCE_EXTENSION`]: anything else below the root was not
/// written by this tool and is left where it is.
///
/// Directories left empty are removed as well, everything below the root but not
/// the root itself: a stale source is often the last thing in its directory, and
/// taking the directory with it is what keeps the tree from filling up with
/// empty folders. That is not counted or reported — the answer is the number of
/// files removed.
///
/// `keep` holds the paths of this run, both the ones it wrote and the ones it
/// left alone, spelled exactly as the run resolved them. The walk spells the
/// same files the same way, since both join the same root.
pub fn prune(root: &Path, keep: &HashSet<PathBuf>) -> Result<usize, Error> {
    let mut deleted = 0;

    // Contents first, so that a directory is visited after whatever was below
    // it: a directory that is empty by the time it is reached is one whose
    // contents were all removed, which is the only kind worth removing.
    for entry in WalkDir::new(root).contents_first(true).follow_links(false) {
        let entry = entry.map_err(|source| Error::Walk {
            path: root.to_path_buf(),
            source,
        })?;

        // The root itself is what `--output` named, and it stays: it is a
        // directory the run was asked to fill in, not one it may take away.
        if entry.path() == root {
            continue;
        }

        if entry.file_type().is_dir() {
            // A directory that still holds something is one to keep, and
            // `remove_dir` refuses it; that refusal is the answer, not a
            // failure to report.
            let _ = fs::remove_dir(entry.path());
            continue;
        }

        if entry.file_type().is_file()
            && entry.path().has_extension(SOURCE_EXTENSION)
            && !keep.contains(entry.path())
        {
            fs::remove_file(entry.path()).map_err(|source| Error::Io {
                path: entry.path().to_path_buf(),
                source,
            })?;
            deleted += 1;
        }
    }

    Ok(deleted)
}
