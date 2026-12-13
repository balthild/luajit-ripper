#![feature(thread_local)]

mod cli;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::args::Cli;
use crate::cli::paths::Sink;
use crate::cli::run;

fn main() -> ExitCode {
    let cli = Cli::parse();

    let options = match cli.options() {
        Ok(options) => options,
        Err(error) => return fail(&error.to_string()),
    };

    let job = match cli.job() {
        Ok(job) => job,
        Err(error) => return fail(&error.to_string()),
    };

    let summary = match run::run(&job, &options, cli.threads()) {
        Ok(summary) => summary,
        Err(error) => return fail(&error.to_string()),
    };

    // A single dump says nothing worth saying: either it worked, or the error
    // above has already been printed.
    if matches!(job.sink, Sink::Tree(_))
        && let Err(error) = summary.report()
    {
        return fail(&error.to_string());
    }

    if summary.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Reports a failure and gives back the exit code for it.
fn fail(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::FAILURE
}
