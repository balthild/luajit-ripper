//! Where one dump's source goes below the output root, and whether it is still
//! current.
//!
//! Both questions are answered from the same place for a write and for a skip,
//! so the two cannot disagree about where a source belongs.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use crate::cli::DumpError;
use crate::cli::paths::{Layout, SOURCE_EXTENSION, parent_of};

// MARK: tree

/// An output directory.
#[derive(Debug)]
pub struct Tree {
    /// Directory the output is written below.
    pub root: PathBuf,
    /// What the run was asked for.
    pub layout: Layout,
}

/// Where one dump is written.
#[derive(Debug)]
pub struct Target {
    /// Path to write the source to.
    pub path: PathBuf,
    /// Whether `path` comes from the chunk name rather than the input location.
    pub from_module: bool,
}

impl Tree {
    /// Where the dump `file` is written, given the chunk name it carries.
    ///
    /// `input` is the directory the walk started from, which is what the
    /// fallback mirrors.
    pub fn target(&self, input: &Path, file: &Path, chunk_name: Option<&str>) -> Target {
        if self.layout.module_structure
            && let Some(relative) = chunk_name.and_then(module_relative_path)
        {
            return Target {
                path: self.root.join(relative),
                from_module: true,
            };
        }
        Target {
            path: self.root.join(mirrored(input, file)),
            from_module: false,
        }
    }

    /// Where `file` would be written, when that is where it already is.
    ///
    /// `None` means there is work to do: either `--incremental` was not asked
    /// for, or the source is missing, out of date, or cannot be looked at.
    pub fn skip(&self, input: &Path, file: &Path, chunk_name: Option<&str>) -> Option<Target> {
        if !self.layout.incremental {
            return None;
        }
        let target = self.target(input, file, chunk_name);
        unchanged(&target.path, file).then_some(target)
    }

    /// Creates the directories `target` needs, below the output root.
    ///
    /// `create_dir_all` is used here: the output root itself is already in
    /// place, so everything created is a subdirectory of a directory this run
    /// was asked to fill in.
    pub fn prepare(&self, target: &Path) -> Result<(), DumpError> {
        let parent = parent_of(target);
        if parent == self.root {
            return Ok(());
        }
        fs::create_dir_all(parent).map_err(|source| DumpError::write(parent, source))
    }
}

// MARK: choosing path

/// Turns the chunk name of a dump into a path relative to the output root.
///
/// Returns `None` when the name does not describe a place to write: a stripped
/// dump has no name, `=` marks a literal name rather than a file, and a name
/// that is empty, absolute, or climbs out of the output directory is refused so
/// that a crafted dump cannot write where it likes.
///
/// The leading `@` is kept as part of the first component, which is what the
/// dumps of a real application look like (`@modules/logic/...`).
pub fn module_relative_path(chunk_name: &str) -> Option<PathBuf> {
    if !chunk_name.starts_with('@') {
        return None;
    }

    // The name is read as a path so that it is split the way the machine that
    // made the dump splits paths: on Windows a `\` in the name is a separator
    // rather than part of a file name, which is what lets a `..` hidden behind
    // one be seen for what it is.
    let mut path = PathBuf::new();
    for component in Path::new(chunk_name).components() {
        // Only a plain name may decide where we write: a root, a prefix or a
        // parent is refused rather than followed.
        let Component::Normal(part) = component else {
            return None;
        };
        path.push(part);
    }
    if path.as_os_str().is_empty() {
        return None;
    }

    // `set_extension` leaves a name that already ends in `.lua` alone.
    path.set_extension(SOURCE_EXTENSION);
    Some(path)
}

/// The output location of `file` when the input tree is being mirrored.
fn mirrored(root: &Path, file: &Path) -> PathBuf {
    let mut path = PathBuf::from(file.strip_prefix(root).unwrap_or(file));
    path.set_extension(SOURCE_EXTENSION);
    path
}

/// A path below `root`, or the path itself when it is not below it.
pub fn below(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

// MARK: stamps

/// Whether `source` was written at the very moment `dump` was made.
///
/// This is what `--incremental` asks, and it is not the same question as "is the
/// source at least as new as its dump": a source someone edited carries the
/// timestamp of the edit, and a dump compiled again carries the timestamp of the
/// compile, so both are out of date — but so is a source rebuilt an hour later
/// that happens to be newer. Only the same moment means the source is the one
/// this dump produced, which is why [`write_source`] puts that moment there.
///
/// Anything that cannot be looked at, and anything that is not a plain file,
/// counts as out of date, so that the run does the work and says whatever is
/// wrong with the dump or with where its source was meant to go, rather than
/// quietly skipping it.
pub fn unchanged(source: &Path, dump: &Path) -> bool {
    let Ok(source) = fs::metadata(source) else {
        return false;
    };
    if !source.is_file() {
        return false;
    }
    let Ok(dump) = fs::metadata(dump) else {
        return false;
    };
    source
        .modified()
        .ok()
        .zip(dump.modified().ok())
        .is_some_and(|(source, dump)| source == dump)
}

/// Writes decompiled source to `target` and optionally stamps it with `dump`'s
/// modification time.
///
/// Without stamping, [`unchanged`] could never be true: a source is written after
/// the dump it came from is read, so its own timestamp is always later than the
/// dump's, and an equality test would say "out of date" for a source that the
/// run has just produced. Copying the time over on the already-open write handle
/// makes the timestamp mean which dump the source belongs to rather than when it
/// happened to be written, while avoiding a second open. A source touched by hand
/// gets a newer time of its own, so it is out of date as well, which is what
/// makes it worth writing again.
pub fn write_source(
    target: &Path,
    source: &str,
    stamp_from: Option<&Path>,
) -> Result<(), DumpError> {
    let mut file = File::create(target).map_err(|error| DumpError::write(target, error))?;
    file.write_all(source.as_bytes())
        .map_err(|error| DumpError::write(target, error))?;

    if let Some(dump) = stamp_from {
        let time = fs::metadata(dump)
            .and_then(|metadata| metadata.modified())
            .map_err(|error| DumpError::write(dump, error))?;
        file.set_modified(time)
            .map_err(|error| DumpError::write(target, error))?;
    }

    Ok(())
}
