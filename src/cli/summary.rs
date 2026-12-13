//! What a run did, and what it says about it.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::cli::outcome::{Done, Outcome};

/// What a run did.
#[derive(Debug, Default)]
pub struct Summary {
    /// Dumps the input produced.
    total: usize,
    /// Dumps that were written.
    ///
    /// The report calls their number successful, less the ones that came out in
    /// part; this is the count of sources that reached the filesystem at all.
    written: usize,
    /// Dumps that were written but had to be given up on in part.
    ///
    /// Every one of these is also counted in `written`; what separates them is
    /// that something inside the chunk was not recovered, so the source is not a
    /// faithful rendering of the dump. Only `--mark-errors` lets a run finish
    /// this way: without it a chunk that cannot be recovered fails outright.
    partial: usize,
    /// Dumps that were left alone because their source was already there.
    ///
    /// These are counted nowhere else: no work was done for them, so they are
    /// neither successful nor failed, and the two together are not the total.
    skipped: usize,
    /// Outputs that were removed because this run did not produce them.
    ///
    /// These are counted nowhere else: they are what an earlier run left that
    /// the output tree is no longer meant to hold. Only `--delete` asks for
    /// them, and a run that was asked for them but held them back leaves this
    /// at zero.
    deleted: usize,
    /// Whether `--delete` was asked for but left undone.
    ///
    /// A run with a failure does not know the whole set of outputs it produced,
    /// so it deletes nothing and says so rather than guessing.
    delete_skipped: bool,
    /// Failures, counted by reason.
    failures: BTreeMap<String, usize>,
    /// Dumps that failed, in input order.
    failed: Vec<(PathBuf, String)>,
    /// Dumps that fell back, in input order, paired with the path written.
    fell_back: Vec<(PathBuf, PathBuf)>,
    /// Paths written more than once, in the order they were seen.
    collided: Vec<PathBuf>,
}

impl Summary {
    /// The summary of a run that only had one dump to look at.
    pub fn one() -> Summary {
        Summary {
            total: 1,
            written: 1,
            ..Default::default()
        }
    }

    /// Whether every dump was written.
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    /// Collects the outcomes of a tree run, in input order.
    pub fn of(outcomes: &[Outcome], module_structure: bool) -> Summary {
        let mut summary = Summary {
            total: outcomes.len(),
            ..Default::default()
        };

        // The paths are checked in input order rather than as the workers
        // finish, so which of two colliding dumps is reported as the second one
        // does not depend on the number of threads.
        let mut seen: HashSet<&Path> = HashSet::new();
        for outcome in outcomes {
            match &outcome.result {
                Done::Written(written) => {
                    summary.written += 1;
                    if written.recovered {
                        summary.partial += 1;
                    }
                    // A path that did not come from the chunk name is one the
                    // run had to fall back on, which is only worth mentioning
                    // when a module path was asked for in the first place.
                    if !written.from_module && module_structure {
                        summary
                            .fell_back
                            .push((outcome.input.clone(), written.target.clone()));
                    }
                    if !seen.insert(&written.target) {
                        summary.collided.push(written.target.clone());
                    }
                }
                // Nothing was written, so there is no path to collide on and no
                // fallback to mention: a skipped dump is only ever counted.
                Done::Skipped(_) => summary.skipped += 1,
                Done::Failed(reason) => {
                    *summary.failures.entry(reason.clone()).or_default() += 1;
                    summary.failed.push((outcome.input.clone(), reason.clone()));
                }
            }
        }

        summary
    }

    /// Takes what deleting the stale outputs found.
    pub fn deleted(&mut self, deleted: usize) {
        self.deleted = deleted;
    }

    /// Records that `--delete` was asked for but left undone.
    pub fn delete_held_back(&mut self) {
        self.delete_skipped = true;
    }

    /// Writes the report to stderr.
    pub fn report(&self) -> io::Result<()> {
        self.report_to(io::stderr().lock())
    }

    /// Formats and writes the report to `out`.
    pub fn report_to(&self, mut out: impl Write) -> io::Result<()> {
        for (input, reason) in &self.failed {
            writeln!(out, "{}: {reason}", input.display())?;
        }
        for (input, target) in &self.fell_back {
            writeln!(
                out,
                "{}: no usable module path in the dump, wrote {}",
                input.display(),
                target.display()
            )?;
        }
        for target in &self.collided {
            writeln!(out, "{}: written more than once", target.display())?;
        }

        if !self.collided.is_empty() {
            writeln!(
                out,
                "{} output paths were written more than once",
                self.collided.len()
            )?;
        }

        let mut reasons: Vec<(&String, &usize)> = self.failures.iter().collect();
        reasons.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (reason, count) in reasons.iter().take(20) {
            writeln!(out, "{count:7}  {reason}")?;
        }

        // What `--delete` did is said in one line, and only when there is
        // something to say: a run without it has nothing to report, and neither
        // has one whose output tree already held nothing but its own output.
        // Empty directories are taken with the stale sources they held, and are
        // not counted or mentioned.
        if self.delete_skipped {
            writeln!(
                out,
                "nothing deleted: a dump failed, so this run's outputs are not known"
            )?;
        } else if self.deleted > 0 {
            writeln!(out, "{} deleted", self.deleted)?;
        }

        // The last line accounts for every dump, so that however much detail
        // the lines above carry, the run is summed up in one place. A dump that
        // came out in part counts as successful, because it was written: what
        // it does not promise is that the source is a faithful rendering. The
        // dumps that were skipped are said only when there are any, since a run
        // without `--incremental` has none to speak of and its last line is the
        // one it has always been.
        let skipped = if self.skipped > 0 {
            format!(", {} skipped", self.skipped)
        } else {
            String::new()
        };
        writeln!(
            out,
            "{} files processed: {} successful, {} partial, {} failed{skipped}",
            self.total,
            self.written - self.partial,
            self.partial,
            self.failed.len(),
        )?;

        out.flush()
    }
}

// MARK: tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::outcome::Written;

    fn outcome(input: &str, target: Option<&str>) -> Outcome {
        Outcome {
            input: PathBuf::from(input),
            shown: target.unwrap_or(input).to_owned(),
            result: match target {
                Some(target) => Done::Written(Written {
                    target: PathBuf::from(target),
                    from_module: false,
                    recovered: false,
                }),
                None => Done::Failed(String::from("boom")),
            },
        }
    }

    fn skipped(input: &str, target: &str) -> Outcome {
        Outcome {
            input: PathBuf::from(input),
            shown: input.to_owned(),
            result: Done::Skipped(PathBuf::from(target)),
        }
    }

    #[test]
    fn colliding_output_paths_are_counted() {
        let outcomes = [
            outcome("a.ljbc", Some("x.lua")),
            outcome("b.ljbc", Some("x.lua")),
        ];
        let summary = Summary::of(&outcomes, true);
        assert_eq!(summary.collided.len(), 1);
        assert_eq!(summary.written, 2);
        assert!(summary.ok());
    }

    #[test]
    fn a_failure_keeps_a_run_from_being_ok() {
        let outcomes = [outcome("a.ljbc", None)];
        let summary = Summary::of(&outcomes, true);
        assert!(!summary.ok());
        assert_eq!(summary.written, 0);
        assert_eq!(summary.failures.get("boom"), Some(&1));
    }

    #[test]
    fn a_recovered_chunk_is_counted_apart_from_a_whole_one() {
        let mut partial = outcome("part.ljbc", Some("part.lua"));
        if let Done::Written(written) = &mut partial.result {
            written.recovered = true;
        }
        let outcomes = [outcome("whole.ljbc", Some("whole.lua")), partial];

        let summary = Summary::of(&outcomes, false);
        // A chunk that came out in part was still written, so it is counted in
        // both numbers; which of the two it lands in is what the run says about
        // the source it wrote.
        assert_eq!(summary.written, 2);
        assert_eq!(summary.partial, 1);
        assert_eq!(summary.written - summary.partial, 1);
        assert_eq!(summary.failed.len(), 0);
        assert!(summary.ok());
    }

    #[test]
    fn a_skipped_dump_is_counted_on_its_own() {
        let outcomes = [
            outcome("done.ljbc", Some("done.lua")),
            // The same output as one that was written, to show a skip cannot
            // collide with it: nothing was written to collide with.
            skipped("left.ljbc", "done.lua"),
        ];

        let summary = Summary::of(&outcomes, false);
        assert_eq!(summary.total, 2);
        assert_eq!(summary.written, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.collided.len(), 0);
        assert_eq!(summary.failed.len(), 0);
        assert!(summary.ok());
    }

    #[test]
    fn report_to_formats_summary_lines() {
        let mut partial = outcome("part.ljbc", Some("part.lua"));
        if let Done::Written(written) = &mut partial.result {
            written.recovered = true;
        }
        let outcomes = [
            outcome("a.ljbc", Some("a.lua")),
            outcome("dup.ljbc", Some("a.lua")),
            partial,
            skipped("skip.ljbc", "skip.lua"),
        ];
        let mut summary = Summary::of(&outcomes, true);
        summary.deleted(3);

        let mut buf = Vec::new();
        summary.report_to(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("a.ljbc: no usable module path in the dump, wrote a.lua\n"));
        assert!(text.contains("a.lua: written more than once\n"));
        assert!(text.contains("1 output paths were written more than once\n"));
        assert!(text.contains("3 deleted\n"));
        assert!(text.contains("4 files processed: 2 successful, 1 partial, 0 failed, 1 skipped\n"));

        let fail_outcomes = [outcome("bad.ljbc", None)];
        let mut fail_summary = Summary::of(&fail_outcomes, false);
        fail_summary.delete_held_back();
        let mut buf = Vec::new();
        fail_summary.report_to(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("bad.ljbc: boom\n"));
        assert!(text.contains("      1  boom\n"));
        assert!(
            text.contains("nothing deleted: a dump failed, so this run's outputs are not known\n")
        );
        assert!(text.contains("1 files processed: 0 successful, 0 partial, 1 failed\n"));
    }
}
