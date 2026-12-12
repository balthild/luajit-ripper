//! Running the decompilation.
//!
//! Dumps are decompiled on a pool of worker threads and written as they finish,
//! but the report is printed once every worker is done and in input order, so
//! what a run says does not depend on how many threads it used.
//!
//! A run over a directory also says where it is as it goes: every dump that
//! comes out is announced on stderr. The workers do not write anything
//! themselves — they send a message down a channel, and the thread that started
//! the run is the only one that ever writes, so the lines cannot be interleaved
//! and the terminal is not asked to render something half written.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use luajit_ripper::Options;

use crate::cli::outcome::{Done, Outcome, Written};
use crate::cli::output::{self, Tree};
use crate::cli::paths::{Job, Sink};
use crate::cli::progress::Progress;
use crate::cli::summary::Summary;
use crate::cli::{DumpError, Error, dump, walk};

// MARK: running jobs

/// Decompiles everything `job` asks for.
pub fn run(job: &Job, options: &Options, threads: usize) -> Result<Summary, Error> {
    match &job.sink {
        Sink::Stdout => to_stdout(&job.input, options),
        Sink::File(path) => to_file(&job.input, options, path),
        Sink::Tree(tree) => to_tree(&job.input, options, tree, threads),
    }
}

/// Decompiles one dump, writing the source to stdout.
fn to_stdout(input: &Path, options: &Options) -> Result<Summary, Error> {
    let decompiled = decompile_single(input, options)?;

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(decompiled.source.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(Error::Stdout)?;

    Ok(Summary::one())
}

/// Decompiles one dump, writing the source to a file.
fn to_file(input: &Path, options: &Options, path: &Path) -> Result<Summary, Error> {
    let decompiled = decompile_single(input, options)?;

    fs::write(path, &decompiled.source).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;

    Ok(Summary::one())
}

/// Decompiles the one dump of a single file run.
fn decompile_single(input: &Path, options: &Options) -> Result<dump::Decompiled, Error> {
    dump::decompile(input, options).map_err(|cause| Error::Failed {
        path: input.to_path_buf(),
        cause,
    })
}

// MARK: writing trees

/// Walks the input directory and decompiles everything it holds.
fn to_tree(input: &Path, options: &Options, tree: &Tree, threads: usize) -> Result<Summary, Error> {
    let files = walk::dumps(input)?;
    let mut progress = Progress::stderr(files.len());
    let batch = Batch {
        files: &files,
        input,
        tree,
        options,
    };

    let outcomes = batch.decompile_all(threads, &mut progress)?;
    progress.finish().map_err(Error::Stderr)?;

    let mut summary = Summary::of(files.len(), &outcomes, tree.layout.module_structure);

    // Deleting is the last thing a run does, and it is done once the run is
    // over: with `--module-structure` the path an output went to comes from the
    // dump's own header, so what the run produced is not known until every dump
    // has been read and answered for.
    if tree.layout.delete {
        delete_stale(tree, &outcomes, &mut summary)?;
    }

    Ok(summary)
}

// MARK: the pool

/// A run over a directory: the dumps and where their sources go.
///
/// The four are what every step of a tree run needs, so they travel together
/// rather than as an argument list that repeats itself at each step.
struct Batch<'a> {
    files: &'a [PathBuf],
    input: &'a Path,
    tree: &'a Tree,
    options: &'a Options,
}

impl Batch<'_> {
    /// Decompiles every dump on a pool, announcing each as it finishes.
    fn decompile_all(
        &self,
        threads: usize,
        progress: &mut Progress<io::Stderr>,
    ) -> Result<Vec<Outcome>, Error> {
        // The workers report on a channel rather than writing themselves: the
        // lines would otherwise be interleaved, and a half written line on a
        // terminal is not something a second writer can take back.
        let (sender, receiver) = mpsc::channel::<(usize, Outcome)>();

        // Every dump is one job and no job depends on another, so there is
        // nothing to schedule beyond handing out the next index: a counter each
        // worker advances on its own keeps the work spread out even when the
        // dumps take very different amounts of time. It lives on this stack
        // rather than behind an `Arc`, and outside the scope rather than in it,
        // because whatever a spawned thread borrows has to outlive the scope's
        // closure, which returns before the threads are joined. `Relaxed` is
        // enough: the counter only has to hand each index out once, and the list
        // was readable before the threads started.
        let next = AtomicUsize::new(0);

        let collected = std::thread::scope(|scope| {
            for _ in 0..workers(threads, self.files.len()) {
                // Each worker owns a sender, and the one made above is dropped
                // below: the loop under this scope ends when the last clone
                // goes.
                let sender = sender.clone();
                let next = &next;

                scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(file) = self.files.get(index) else {
                            break;
                        };

                        let outcome = self.work(file);

                        // A closed channel means the receiver is gone, which
                        // can only happen after a failure to write the progress,
                        // and the run is ending anyway.
                        if sender.send((index, outcome)).is_err() {
                            break;
                        }
                    }
                });
            }

            drop(sender);

            // The outcomes are named here, as they arrive: this is the only
            // thread that writes, and it writes in the order the dumps were
            // finished. The report is built afterwards and in input order, so
            // how many threads ran the work still does not change what the run
            // says.
            let mut collected = Vec::from_fn(self.files.len(), |_| None::<Outcome>);
            for (index, outcome) in receiver {
                // A dump that was left out says nothing: the whole point of
                // leaving it out is that there is nothing to report about it.
                // Its turn is still taken, so the names that do come by are
                // numbered by how far the run has got rather than by how many
                // were written.
                match &outcome.result {
                    Done::Skipped(_) => progress.skip(),
                    _ => progress.step(&outcome.shown).map_err(Error::Stderr)?,
                }
                collected[index] = Some(outcome);
            }

            // The loop ended because the last worker dropped its sender, so the
            // work is over and there is nothing left to wait for: the scope
            // joins the workers on the way out.
            Ok::<_, Error>(collected)
        })?;

        // A worker sends exactly one outcome per dump, so every slot is filled.
        Ok(collected.into_iter().flatten().collect())
    }

    /// Decompiles one dump and writes it below the output root.
    fn work(&self, file: &Path) -> Outcome {
        // A dump whose output is named after its module path cannot be checked
        // without the name, and the name is in the header, so that one case
        // reads the header before deciding. A mirrored output is worked out
        // from the input path, which is already known, and reads nothing.
        let named = (self.tree.layout.incremental && self.tree.layout.module_structure)
            .then(|| dump::chunk_name(file))
            .flatten();

        let (result, shown) = match self.produce(file, named.as_deref()) {
            Ok((done, shown)) => (done, shown),
            Err(failure) => (
                Done::Failed(failure.to_string()),
                output::below(self.input, file),
            ),
        };

        Outcome {
            input: file.to_path_buf(),
            shown,
            result,
        }
    }

    /// The work of one dump, and the name its progress line carries.
    ///
    /// A dump that was written is named by its output path, one that failed by
    /// its input path: there is no output path to name it by. A skipped dump is
    /// named like a written one, since its source is where it would have gone.
    fn produce(&self, file: &Path, named: Option<&str>) -> Result<(Done, String), DumpError> {
        let tree = self.tree;

        if let Some(target) = tree.skip(self.input, file, named) {
            let shown = output::below(&tree.root, &target.path);
            return Ok((Done::Skipped(target.path), shown));
        }

        let decompiled = dump::decompile(file, self.options)?;
        let target = tree.target(self.input, file, decompiled.name.as_deref());
        tree.prepare(&target.path)?;
        fs::write(&target.path, &decompiled.source)
            .map_err(|source| DumpError::write(&target.path, source))?;
        // The source is written after the dump was read, so on its own it would
        // say it is newer than the dump it came from and never be left alone
        // again. Carrying the dump's time over is what lets the next run tell
        // that the two still belong together; see `output::stamp`. Only an
        // incremental run does it, so a plain run leaves the times it always
        // used to.
        if tree.layout.incremental {
            output::stamp(&target.path, file)?;
        }

        let shown = output::below(&tree.root, &target.path);
        let written = Written {
            target: target.path,
            from_module: target.from_module,
            recovered: decompiled.recovered,
        };
        Ok((Done::Written(written), shown))
    }
}

/// How many workers to start.
///
/// `--threads 0` asks for one per CPU, which has to be turned into a count
/// before threads can be spawned; and starting more workers than there are
/// dumps would only have them find the counter already past the end.
fn workers(threads: usize, dumps: usize) -> usize {
    let asked = match threads {
        0 => std::thread::available_parallelism().map_or(1, |cpus| cpus.get()),
        asked => asked,
    };
    asked.min(dumps)
}

// MARK: cleanup

/// Removes the outputs below the root that this run did not produce.
///
/// The paths the run keeps are the ones it wrote and the ones `--incremental`
/// left alone, worked out exactly as the run resolved them, so the tree that is
/// walked and the paths that are kept cannot disagree about where an output
/// belongs.
///
/// A run that failed a dump is not one that knows what it produced: that dump
/// may have an output from an earlier run, which may be perfectly good, while
/// the run has just said it could not read the dump. Nothing is deleted and the
/// report says why, which is what keeps `--delete` safe on a tree that is not
/// always decompilable.
fn delete_stale(tree: &Tree, outcomes: &[Outcome], summary: &mut Summary) -> Result<(), Error> {
    if outcomes
        .iter()
        .any(|outcome| matches!(outcome.result, Done::Failed(_)))
    {
        summary.delete_held_back();
        return Ok(());
    }

    let keep: HashSet<PathBuf> = outcomes
        .iter()
        .filter_map(|outcome| match &outcome.result {
            Done::Written(written) => Some(written.target.clone()),
            Done::Skipped(target) => Some(target.clone()),
            Done::Failed(_) => None,
        })
        .collect();

    summary.deleted(walk::prune(&tree.root, &keep)?);

    Ok(())
}
