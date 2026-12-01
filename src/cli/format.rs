//! `camello format`, over one source or over a tree.

use super::*;

/// What formatting one file came to.
pub(super) struct Formatted {
    /// Rendered diagnostics, if the file did not parse cleanly.
    pub(super) diagnostics: Vec<String>,
    /// Whether the formatted text differs from what is on disk.
    pub(super) changed: bool,
    /// What went wrong before formatting could even be attempted.
    pub(super) failure: Option<String>,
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
        // A file camello could not read, or would not rewrite, is not routine
        // and is named whatever was asked for: it is the difference between a
        // tree that is formatted and one that was skipped in places.
        if let Some(failure) = &report.failure {
            failed += 1;
            writeln!(err, "{path}: {failure}").into_diagnostic()?;
            continue;
        }
        if !report.diagnostics.is_empty() {
            with_diagnostics += 1;
            let diagnostics = plural(report.diagnostics.len(), "diagnostic");
            writeln!(err, "{path}: left alone, {diagnostics}").into_diagnostic()?;
            // The diagnostics themselves are a screenful each, and they are all
            // still there in `camello format <that file>`.
            if list_different {
                for diagnostic in &report.diagnostics {
                    for line in diagnostic.lines() {
                        writeln!(err, "    {line}").into_diagnostic()?;
                    }
                }
            }
            continue;
        }
        if report.changed {
            changed += 1;
            if name_them {
                writeln!(out, "{path}").into_diagnostic()?;
            }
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
) -> Formatted {
    let failed = |failure: String| Formatted {
        diagnostics: Vec::new(),
        changed: false,
        failure: Some(failure),
    };

    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return failed(error.to_string()),
    };
    let Some((input, encoding)) = encodings.decode(&bytes) else {
        return failed(format!("not decodable as {}", encodings.names()));
    };

    let (formatted, errors) = format_perl_with_options(&input, options);
    let diagnostics: Vec<String> = errors
        .into_iter()
        .map(|error| format!("{:?}", Report::new(error)))
        .collect();

    // A file the parser had something to say about is reported and left alone.
    // The same answer whichever way it was asked for: one path, several, or the
    // directory above them ([`format_file`]).
    if !diagnostics.is_empty() {
        return Formatted {
            diagnostics,
            changed: false,
            failure: None,
        };
    }

    let changed = formatted != input;
    if changed && !check {
        if let Err(error) = write_with_encoding(path, &formatted, encoding) {
            return failed(format!("{error}"));
        }
    }

    Formatted {
        diagnostics,
        changed,
        failure: None,
    }
}

/// `camello format` over the one source it was given.
///
/// Where the result goes is the whole of what is decided here, and a file it
/// came from is where it goes: formatting a file is a thing done *to* the file.
/// A source that is not a file — stdin, `-e` — has nowhere to be put back, so
/// it goes to stdout, which is also what `--output -` asks for by name.
#[allow(clippy::too_many_arguments)]
pub(super) fn format_file(
    path: Option<PathBuf>,
    ignored: Option<camello_sema::workspace::Ignored>,
    eval: Option<String>,
    eval_escape: Option<String>,
    check: bool,
    output: Option<PathBuf>,
    encodings: &Encodings,
    options: &FormatterOptions,
) -> Result<Exit> {
    // Read from file or standard input
    let (input, source_name, encoding) =
        read_source(path.as_deref(), eval, eval_escape, encodings)?;

    // `-` is standard output under the flag that otherwise names a file, so
    // that "do not write it back" is one thing to say however it is meant.
    let destination = match output {
        Some(named) if named == Path::new("-") => None,
        Some(named) => Some(named),
        None => path,
    };

    // Left alone as a source with a parse error is, except that nothing went
    // wrong: the run did what the project asked.
    if let Some(why) = ignored {
        eprintln!("Left '{source_name}' alone: ignored by {why}.");
        if !check && destination.is_none() {
            print!("{input}");
            io::stdout().flush().into_diagnostic()?;
        }
        return Ok(Exit::Success);
    }

    // Execute formatting
    let (formatted, errors) = format_perl_with_options(&input, options);

    // A source the parser had something to say about is reported and left
    // alone, and one source is no exception: an editor that formats on save and
    // a pre-commit hook both hand over a file at a time, so the one-source path
    // is the one a best-effort rewrite of an unparsed file actually takes. A
    // `.pl` holding SQL is what it cost. What comes out is what went in — "left
    // alone" says the same thing wherever the result was going — and the exit
    // status carries the rest.
    if !errors.is_empty() {
        eprintln!("Parse error in '{source_name}':");
        for e in errors {
            eprintln!("{:?}", Report::new(e));
        }
        eprintln!("Left '{source_name}' alone.");
        if !check && destination.is_none() {
            print!("{input}");
            io::stdout().flush().into_diagnostic()?;
        }
        return Ok(Exit::Failure);
    }

    if check {
        // A file that is already formatted is the answer nobody needs a
        // sentence for; one that is not is named, so that the name can be piped
        // somewhere, and the exit status carries the rest.
        if input != formatted {
            println!("{source_name}");
            return Ok(Exit::Failure);
        }
        return Ok(Exit::Success);
    }

    match destination {
        Some(path) => write_with_encoding(path.as_path(), &formatted, encoding)?,
        None => {
            print!("{formatted}");
            io::stdout().flush().into_diagnostic()?;
        }
    }

    Ok(Exit::Success)
}
