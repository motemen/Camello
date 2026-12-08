//! `camello format`, over one source or over a tree.

use super::*;

use crate::source::Unreadable;

/// What formatting one source came to.
///
/// `Text` is the formatted text while the caller still has somewhere to put
/// it, and `()` once a tree has put it back over its file: a tree keeps every
/// file's report until its summary, which has no use for the text.
#[derive(Debug, PartialEq)]
pub(super) enum Outcome<Text = String> {
    /// Already formatted.
    Unchanged,
    /// Formatted differently from how it came in.
    Changed(Text),
    /// The parser had something to say about it, rendered; left alone.
    Unparsed(Vec<String>),
}

/// What one file of a tree came to, or why camello could not read or write it.
pub(super) type FileReport = std::result::Result<Outcome<()>, String>;

/// What `camello format` over one source was asked to do with it.
pub(super) struct Asked {
    /// Say whether it is formatted rather than put the result anywhere.
    pub(super) check: bool,
    /// `--output`: somewhere else to put the result, `-` for standard output.
    pub(super) output: Option<PathBuf>,
    pub(super) encodings: Encodings,
    pub(super) options: FormatterOptions,
}

/// Format one source that has already been read.
///
/// A source the parser had something to say about is reported and left alone,
/// whichever way it was asked for: one path, several, or the directory above
/// them. Both [`format_one`] and [`format_file`] come through here, so that is
/// one decision rather than two kept equal.
pub(super) fn format_source(text: &str, options: &FormatterOptions) -> Outcome {
    let (formatted, errors) = format_perl_with_options(text, options);
    if !errors.is_empty() {
        return Outcome::Unparsed(
            errors
                .into_iter()
                .map(|error| format!("{:?}", Report::new(error)))
                .collect(),
        );
    }
    if formatted == text {
        Outcome::Unchanged
    } else {
        Outcome::Changed(formatted)
    }
}

/// `camello format` over files and directories, in parallel.
///
/// The formatted text of a tree has nowhere to go but back over the tree, so
/// that is where it goes. `--check` is how to ask without being answered in
/// rewritten files, and version control is what makes a run that was not wanted
/// undoable — the same bargain every formatter that walks a directory makes.
///
/// A run that did what it was asked says so in one line. Naming five hundred
/// files that were reformatted is a list nobody reads, and the version control
/// the tree is under already keeps it — so the names are behind
/// `--list-different`, and what stays is what a run cannot be understood
/// without: the files that were left alone, and why.
pub(super) fn format_tree(
    paths: &[PathBuf],
    check: bool,
    list_different: bool,
    walk: &WalkArgs,
    jobs: Option<usize>,
    encodings: &Encodings,
    options: &FormatterOptions,
) -> Result<Exit> {
    let files = walk.collect(paths)?;

    let reports = in_parallel(&files, jobs, |path| {
        format_one(path, check, encodings, options)
    });

    // Standard output carries the answer and nothing else — under `--check`
    // and `--list-different`, one path per line, which is the shape a CI step
    // or a pre-commit hook reads. Everything said *about* the run — a file left
    // alone and why, the summary — goes to standard error, where a lone file's
    // parse error already goes (`format_file`) and where `camello check` puts
    // its summary.
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let stderr = io::stderr();
    let mut err = stderr.lock();
    // `--check` is a question about which files those are, so it answers with
    // them; `--write` has already done the thing and only names them on request.
    let name_them = list_different || check;
    let (mut changed, mut with_diagnostics, mut failed) = (0usize, 0usize, 0usize);
    for (path, report) in files.iter().zip(&reports) {
        let path = path.display();
        match report {
            // A file camello could not read, or would not rewrite, is not
            // routine and is named whatever was asked for: it is the difference
            // between a tree that is formatted and one that was skipped in
            // places.
            Err(failure) => {
                failed += 1;
                writeln!(err, "{path}: {failure}").into_diagnostic()?;
            }
            Ok(Outcome::Unparsed(diagnostics)) => {
                with_diagnostics += 1;
                let count = plural(diagnostics.len(), "diagnostic");
                writeln!(err, "{path}: left alone, {count}").into_diagnostic()?;
                // The diagnostics themselves are a screenful each, and they are
                // all still there in `camello format <that file>`.
                if list_different {
                    for diagnostic in diagnostics {
                        for line in diagnostic.lines() {
                            writeln!(err, "    {line}").into_diagnostic()?;
                        }
                    }
                }
            }
            Ok(Outcome::Changed(())) => {
                changed += 1;
                if name_them {
                    writeln!(out, "{path}").into_diagnostic()?;
                }
            }
            Ok(Outcome::Unchanged) => {}
        }
    }

    let total = files.len();
    let mut summary = if check {
        format!(
            "{changed} of {} would be reformatted",
            plural(total, "file")
        )
    } else {
        format!("formatted {changed} of {}", plural(total, "file"))
    };
    if with_diagnostics > 0 {
        summary.push_str(&format!(", {with_diagnostics} left alone"));
    }
    if failed > 0 {
        summary.push_str(&format!(", {failed} unreadable"));
    }
    writeln!(err, "{summary}").into_diagnostic()?;

    // A file nobody could parse cleanly is not "formatted", and `--check` in a
    // pipeline wants to hear about it.
    if failed > 0 || with_diagnostics > 0 || (check && changed > 0) {
        return Ok(Exit::Failure);
    }
    Ok(Exit::Success)
}

/// Format one file of a tree: read it, format it, and write it back if asked.
pub(super) fn format_one(
    path: &Path,
    check: bool,
    encodings: &Encodings,
    options: &FormatterOptions,
) -> FileReport {
    let source =
        Source::try_read(Origin::File(path.to_path_buf()), encodings).map_err(|why| match why {
            Unreadable::Io(error) => error.to_string(),
            Unreadable::Undecodable => format!("not decodable as {}", encodings.names()),
        })?;

    Ok(match format_source(&source.text, options) {
        Outcome::Unchanged => Outcome::Unchanged,
        Outcome::Unparsed(diagnostics) => Outcome::Unparsed(diagnostics),
        Outcome::Changed(formatted) => {
            if !check {
                write_with_encoding(path, &formatted, source.encoding)
                    .map_err(|error| format!("{error}"))?;
            }
            Outcome::Changed(())
        }
    })
}

/// `camello format` over the one source it was given.
///
/// Where the result goes is the whole of what is decided here, and a file it
/// came from is where it goes: formatting a file is a thing done *to* the file.
/// A source that is not a file — stdin, `-e` — has nowhere to be put back, so
/// it goes to stdout, which is also what `--output -` asks for by name.
pub(super) fn format_file(
    origin: Origin,
    ignored: Option<camello_sema::workspace::Ignored>,
    asked: &Asked,
) -> Result<Exit> {
    let source = Source::read(origin, &asked.encodings)?;
    let name = &source.name;

    // `-` is standard output under the flag that otherwise names a file, so
    // that "do not write it back" is one thing to say however it is meant.
    let destination = match &asked.output {
        Some(named) if named == Path::new("-") => None,
        Some(named) => Some(named.as_path()),
        None => source.file.as_deref(),
    };
    let put = |text: &str| -> Result<()> {
        match destination {
            Some(path) => write_with_encoding(path, text, source.encoding),
            None => {
                print!("{text}");
                io::stdout().flush().into_diagnostic()
            }
        }
    };
    // What comes out of a source left alone is what went in: nothing where the
    // result was going to a file, which already holds it, and the source again
    // where it was going to standard output. `--check` puts nothing anywhere.
    let leave_alone = || -> Result<()> {
        if !asked.check && destination.is_none() {
            put(&source.text)?;
        }
        Ok(())
    };

    // Left alone as a source with a parse error is, except that nothing went
    // wrong: the run did what the project asked.
    if let Some(why) = ignored {
        eprintln!("Left '{name}' alone: ignored by {why}.");
        leave_alone()?;
        return Ok(Exit::Success);
    }

    let formatted = match format_source(&source.text, &asked.options) {
        // One source is no exception to being left alone: an editor that
        // formats on save and a pre-commit hook both hand over a file at a
        // time, so the one-source path is the one a best-effort rewrite of an
        // unparsed file actually takes. A `.pl` holding SQL is what it cost.
        // The exit status carries the rest.
        Outcome::Unparsed(diagnostics) => {
            eprintln!("Parse error in '{name}':");
            for diagnostic in diagnostics {
                eprintln!("{diagnostic}");
            }
            eprintln!("Left '{name}' alone.");
            leave_alone()?;
            return Ok(Exit::Failure);
        }
        Outcome::Unchanged => None,
        Outcome::Changed(formatted) => Some(formatted),
    };

    if asked.check {
        // A file that is already formatted is the answer nobody needs a
        // sentence for; one that is not is named, so that the name can be piped
        // somewhere, and the exit status carries the rest.
        if formatted.is_some() {
            println!("{name}");
            return Ok(Exit::Failure);
        }
        return Ok(Exit::Success);
    }

    put(formatted.as_deref().unwrap_or(&source.text))?;
    Ok(Exit::Success)
}
