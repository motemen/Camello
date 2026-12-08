use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Report, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::check::plural;
use crate::source::{read_source, write_with_encoding, Encodings};
use crate::{format_perl_with_options, parse_perl, DelimiterSpacing, Exit, FormatterOptions};

mod args;
mod dump;
mod format;
mod invariants;
mod progress;
mod tally;
#[cfg(test)]
mod tests;

pub use args::*;
use dump::*;
use format::*;
use invariants::*;
use progress::*;
use tally::*;

/// Run the command line, and say how it came out.
///
/// An `Err` is a run that could not do what it was asked at all — a flag it
/// cannot read, a file it cannot open — and `main` exits 1 on it, as it does
/// on [`Exit::Failure`]. Nothing below here ends the process.
pub fn run() -> Result<Exit> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Format {
            paths,
            eval,
            eval_escape,
            check,
            // Asks for the default; see the flag.
            write: _,
            walk,
            jobs: JobsArg { jobs },
            stop_on_first_error,
            list_different,
            output,
            encoding: EncodingArg {
                encoding: encodings,
            },
            layout,
        } => {
            if stop_on_first_error {
                eprintln!(
                    "warning: --stop-on-first-error is deprecated and does nothing; \
                     a source that does not parse is reported and left alone"
                );
            }
            // One source can be sent somewhere. A tree cannot: there is no one
            // place for five hundred files to go, and nothing to say about them
            // afterwards but a tally — so the two are different commands
            // wearing one name, and this is where they part.
            if is_a_tree(&paths) {
                if output.is_some() {
                    return Err(miette::miette!(
                        "--output takes one source; a tree is written back over itself"
                    ));
                }
                return format_tree(
                    &paths,
                    check,
                    list_different,
                    &walk,
                    jobs,
                    &encodings.unwrap_or_default(),
                    &layout.to_options(),
                );
            }
            // One file is still a file named, and what `.camelloignore` and
            // `--exclude` leave out they leave out here too: a pre-commit hook
            // hands files over one at a time.
            let path = paths.into_iter().next();
            let ignored = match &path {
                Some(path) => walk.ignore()?.named(path).into_diagnostic()?,
                None => None,
            };
            format_file(
                path,
                ignored,
                eval,
                eval_escape,
                check,
                output,
                &encodings.unwrap_or_default(),
                &layout.to_options(),
            )
        }
        Commands::Check { args } => {
            crate::check::run(&args.into_request(camello_sema::Options::default())?)
        }
        Commands::Lsp => {
            // Everything about the protocol — the runtime included — is
            // `camello-lsp`'s. What the command line owns is the name of the
            // subcommand (`docs/lsp.md`, "The crate and the runtime").
            camello_lsp::run().into_diagnostic()?;
            Ok(Exit::Success)
        }
        Commands::Dev { command } => match command {
            DevCommands::Dump {
                path,
                eval,
                eval_escape,
                quiet,
                very_quiet,
                stop_on_first_error,
                encoding: EncodingArg {
                    encoding: encodings,
                },
            } => dump_file(
                path.as_deref(),
                eval,
                eval_escape,
                quiet,
                very_quiet,
                stop_on_first_error,
                &encodings.unwrap_or_default(),
            ),
            DevCommands::Check {
                paths,
                jobs: JobsArg { jobs },
                only,
                list_invariants,
                verbosity: VerbosityArgs { quiet, verbose },
                walk,
                encoding: EncodingArg {
                    encoding: encodings,
                },
            } => {
                if list_invariants {
                    print_invariants();
                    return Ok(Exit::Success);
                }
                let wanted = only.unwrap_or_else(|| crate::invariants::Invariant::ALL.to_vec());
                check_paths(
                    &paths,
                    jobs,
                    &wanted,
                    quiet,
                    verbose,
                    &walk,
                    &encodings.unwrap_or_default(),
                )
            }
            DevCommands::DeparseNormalize => {
                // Lossy, as a deparse run by `perl-deparse` is read: B::Deparse
                // echoes the source's bytes, whatever encoding they are in.
                let mut raw = Vec::new();
                io::stdin()
                    .read_to_end(&mut raw)
                    .map_err(|error| miette::miette!("could not read standard input: {error}"))?;
                for line in crate::invariants::deparse::normalise(&String::from_utf8_lossy(&raw)) {
                    println!("{line}");
                }
                Ok(Exit::Success)
            }
            DevCommands::Index {
                paths,
                edits,
                edit_file,
                cache,
            } => {
                run_index_bar(paths, edits, edit_file, cache)?;
                Ok(Exit::Success)
            }
            DevCommands::PerlDeparse {
                paths,
                jobs: JobsArg { jobs },
                verbosity: VerbosityArgs { quiet, verbose },
                walk,
                encoding: EncodingArg {
                    encoding: encodings,
                },
            } => {
                // Better here than 4000 files later, one failed spawn at a time.
                if !crate::invariants::deparse::available() {
                    return Err(miette::miette!("no working perl on PATH"));
                }
                check_paths(
                    &paths,
                    jobs,
                    &[crate::invariants::Invariant::Deparse],
                    quiet,
                    verbose,
                    &walk,
                    &encodings.unwrap_or_default(),
                )
            }
        },
    }
}

/// Is this a set of paths to walk, rather than one source to print?
///
/// A directory always is; so is more than one path, whatever they are.
fn is_a_tree(paths: &[PathBuf]) -> bool {
    paths.len() > 1 || paths.first().is_some_and(|path| path.is_dir())
}

/// Apply `job` to every item, on as many threads as asked for, and give the
/// results back in the order the items were in — and how many threads that
/// will be.
///
/// Formatting one file has nothing to do with formatting the next — no shared
/// state, no ordering — so the only thing this has to preserve is the order of
/// the *output*, which it does by writing each result into its own slot. The
/// alternative is printing from the workers, which makes a run's output depend
/// on how the scheduler felt.
///
/// Both live in [`camello_sema::workspace`] now: `camello lsp` walks a tree
/// and runs the declaration pass over it exactly as `check` does, and it
/// cannot reach into the binary that depends on it (`docs/lsp.md`, "The
/// index"). The names stay because they are what the rest of this module says.
pub(crate) use camello_sema::workspace::{in_parallel, worker_count};

/// Every file below `path` whose extension is one this command reads.
pub(crate) fn collect_perl_files(
    path: &Path,
    extensions: &[&str],
    ignore: &camello_sema::workspace::Ignore,
    into: &mut Vec<PathBuf>,
) -> Result<()> {
    if let Some(why) =
        camello_sema::workspace::collect_files(path, extensions, ignore, into).into_diagnostic()?
    {
        eprintln!("Left '{}' alone: ignored by {why}.", path.display());
    }
    Ok(())
}
