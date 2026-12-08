//! `camello dev check` and `dev perl-deparse`: the invariants, asked of a
//! tree, and the report they come to.

use super::*;

/// `text` broken into lines of at most `width` columns, on word boundaries.
///
/// A paragraph written as one long string in the source is the only sane way to
/// keep it editable; a terminal wants it in lines. Words longer than `width`
/// get their own line rather than being cut.
pub(super) fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

/// `camello dev check --list-invariants`: every check `dev check` asks, and
/// where the one it does not ask went.
pub(super) fn print_invariants() {
    use crate::invariants::Invariant;

    /// The width the descriptions are wrapped to: a terminal's worth, less the
    /// indent, whatever the terminal is — this is a list to read, not a block
    /// to redraw.
    const WIDTH: usize = 72;

    let mut heading = None;
    for (index, invariant) in Invariant::ALL.iter().enumerate() {
        if index > 0 {
            println!();
        }
        if heading != Some(invariant.subject()) {
            heading = Some(invariant.subject());
            println!("---- {}", invariant.subject().heading());
            println!();
        }
        println!("{:<17}{}", invariant.slug(), invariant.name());
        for line in wrapped(invariant.description(), WIDTH) {
            println!("    {line}");
        }
    }
    // The one question that is not asked here, said once so that a reader
    // looking for it in this list finds where it went instead of concluding
    // that camello does not ask it.
    println!();
    println!("---- not asked here: `camello dev perl-deparse` asks it, by running perl");
    println!();
    println!(
        "{:<17}{}",
        Invariant::Deparse.slug(),
        Invariant::Deparse.name()
    );
    for line in wrapped(Invariant::Deparse.description(), WIDTH) {
        println!("    {line}");
    }
}

/// One invariant `--only` named, by its slug.
pub(super) fn invariant(slug: &str) -> std::result::Result<crate::invariants::Invariant, String> {
    use crate::invariants::Invariant;

    let slug = slug.trim();
    // Opting in to running a perl is a command of its own, so say so rather
    // than call a name this command knows unknown — under either spelling,
    // since the bare `deparse` is what is in anybody's shell history.
    if slug == Invariant::Deparse.slug() || slug == "deparse" {
        return Err(format!(
            "{slug} is not asked here; `camello dev perl-deparse` is the command that asks it"
        ));
    }
    Invariant::ALL
        .iter()
        .copied()
        .find(|kind| kind.slug() == slug)
        .ok_or_else(|| format!("unknown invariant {slug:?}; --list-invariants prints them"))
}

/// `camello dev check` and `dev perl-deparse`: run the invariants over files,
/// directories, or stdin.
///
/// [`Exit::Failure`] when anything is violated, so it can gate a corpus run.
pub(super) fn check_paths(
    paths: &[PathBuf],
    jobs: Option<usize>,
    wanted: &[crate::invariants::Invariant],
    quiet: bool,
    verbose: bool,
    walk: &WalkArgs,
    encodings: &Encodings,
) -> Result<Exit> {
    use crate::invariants::{check_report, Invariant};

    let files = walk.collect(paths)?;

    // No paths at all means stdin, so the command composes with a pipeline the
    // way `format` does. `None` is a file this command has nothing to say about
    // — unreadable, or not decodable with this encoding, neither of which is a
    // violation.
    // A run over a tree takes long enough that a violation is worth having when
    // it is found rather than when the last file is done, and `--verbose` is the
    // reader asking for everything anyway. Only where there is a block to scroll
    // it away from, though: piped into a file, the report at the end is the one
    // that is in a settled order, and stdin is one file with the report already
    // under it.
    let mut as_found = false;

    let checked: Vec<Option<(String, crate::invariants::Outcome)>> = if paths.is_empty() {
        let mut bytes = Vec::new();
        io::stdin().read_to_end(&mut bytes).into_diagnostic()?;
        let Some((decoded, _)) = encodings.decode(&bytes) else {
            return Err(miette::miette!(
                "stdin is not decodable as {}; refusing a lossy check",
                encodings.names()
            ));
        };
        vec![Some((
            "<stdin>".to_string(),
            check_report(&decoded, wanted),
        ))]
    } else {
        let progress = Progress::new(files.len(), worker_count(jobs, files.len()));
        as_found = verbose && progress.on;
        let checked = in_parallel(&files, jobs, |path| {
            let slot = progress.taken(path);
            let checked = (|| {
                let bytes = fs::read(path).ok()?;
                let (decoded, _) = encodings.decode(&bytes)?;
                Some((path.display().to_string(), check_report(&decoded, wanted)))
            })();
            let violated = checked
                .as_ref()
                .is_some_and(|(_, outcome)| !outcome.violations.is_empty());

            // What the run has to say about this file, if it has anything: a
            // file that answered every question asked of it is not news, and
            // four thousand lines saying so would bury the few that are. The
            // order is the one the workers arrive in, which is the price of
            // saying it now rather than when the last one is done; the tally
            // below is still in the order the files were asked about.
            let verdict = match &checked {
                None => Some("skipped".to_string()),
                Some((_, outcome)) if !outcome.violations.is_empty() => {
                    let mut slugs: Vec<&str> = outcome
                        .violations
                        .iter()
                        .map(|violation| violation.invariant.slug())
                        .collect();
                    slugs.dedup();
                    Some(format!("FAIL {}", slugs.join(" ")))
                }
                // Not a failure and not a pass: nobody could answer, and which
                // files those were is the thing the closing table can only
                // count.
                Some((_, outcome)) => outcome
                    .unanswered
                    .first()
                    .map(|unanswered| format!("n/a {}", unanswered.why)),
            };
            let mut said: Vec<String> = verdict
                .map(|verdict| progress.verdict(path, &verdict))
                .into_iter()
                .collect();
            // The evidence under the verdict, for the run that asked to see it
            // as it happens. It stays on the screen; the block scrolls it up.
            if as_found && violated {
                if let Some((label, outcome)) = &checked {
                    let mut evidence = Vec::new();
                    for violation in &outcome.violations {
                        let _ = write_violation(&mut evidence, label, violation, quiet);
                    }
                    said.extend(
                        String::from_utf8_lossy(&evidence)
                            .lines()
                            .map(str::to_string),
                    );
                }
            }
            progress.finished(slot, violated, &said);
            checked
        });
        // Before a single line of the report: the block is written without a
        // trailing newline, and anything printed over it inherits its tail.
        progress.clear();
        checked
    };

    let sources = checked.iter().flatten().count();
    let skipped = checked.len() - sources;
    let mut offenders: Vec<(&str, Vec<&'static str>)> = Vec::new();
    let mut unanswered_for: Vec<(&str, Vec<&'static str>)> = Vec::new();
    // Three columns per invariant, not one count: an invariant that was never
    // answered for a file — it did not parse, perl would not load it — is not
    // one that passed, and a report that says so is a corpus called clean when
    // most of it was never looked at.
    let mut tally: Vec<Tally> = Invariant::ALL
        .iter()
        .copied()
        .chain(
            wanted
                .iter()
                .copied()
                .filter(|kind| !Invariant::ALL.contains(kind)),
        )
        .map(|kind| Tally {
            invariant: kind,
            ok: 0,
            failed: 0,
            unanswered: Vec::new(),
        })
        .collect();

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut reported = false;
    let mut messages = Messages::default();
    for (label, outcome) in checked.iter().flatten() {
        for entry in &mut tally {
            // `clean-parse` is asked whether or not it was selected: it is the
            // prerequisite the rest are unanswered without.
            let asked =
                entry.invariant == Invariant::CleanParse || wanted.contains(&entry.invariant);
            if !asked {
                continue;
            }
            if outcome
                .violations
                .iter()
                .any(|violation| violation.invariant == entry.invariant)
            {
                entry.failed += 1;
            } else if let Some(unanswered) = outcome
                .unanswered
                .iter()
                .find(|unanswered| unanswered.invariant == entry.invariant)
            {
                entry.unanswered.push(unanswered.why);
            } else {
                entry.ok += 1;
            }
        }

        // An invariant nobody could answer is not a violation and does not
        // colour the exit status, but it is the reader's business why. It is
        // collected rather than printed here: a corpus checked outside the tree
        // it was installed in answers the same sentence about @INC three
        // hundred times, and three hundred copies of one sentence is not more
        // information than one copy and a count.
        for unanswered in outcome.unanswered.iter().filter(|it| !it.detail.is_empty()) {
            messages.record(unanswered, label);
        }

        // The messages above are grouped by what was said, which answers why a
        // run went unanswered and not which files it went unanswered for. That
        // is the same question the violation list below answers, and it is
        // asked of the unanswered too — but not of a file that is about to be
        // named as violating something, because its questions went unanswered
        // *because* of that, and the same list twice says nothing the second
        // time.
        if outcome.violations.is_empty() && !outcome.unanswered.is_empty() {
            let mut why: Vec<&'static str> = outcome
                .unanswered
                .iter()
                .map(|unanswered| unanswered.why.as_str())
                .collect();
            why.sort_unstable();
            why.dedup();
            unanswered_for.push((label.as_str(), why));
        }

        if outcome.violations.is_empty() {
            continue;
        }
        offenders.push((
            label.as_str(),
            outcome
                .violations
                .iter()
                .map(|violation| violation.invariant.slug())
                .collect(),
        ));
        for violation in &outcome.violations {
            reported = true;
            if !as_found {
                write_violation(&mut out, label, violation, quiet)?;
            }
        }
    }

    let violated = offenders.len();

    // Why the unanswered went unanswered, in the words of whatever declined,
    // once each. `--quiet` is a request for one line per finding and no
    // evidence, which this is; `--verbose` asks for every message and every
    // file that got it.
    if !quiet && !messages.is_empty() {
        if reported {
            writeln!(out).into_diagnostic()?;
        }
        reported = true;
        writeln!(out, "---- what could not be answered, and why").into_diagnostic()?;
        messages.report(&mut out, verbose)?;
    }

    // Which questions were asked, and how each of them came out — every one of
    // them, not only the violated ones, so that a run where everything passed
    // reads differently from a run where nothing was asked.
    if reported {
        writeln!(out).into_diagnostic()?;
    }
    writeln!(
        out,
        "---- {:<20}{:<8}{:>5}{:>8}{:>6}",
        "invariants", "result", "ok", "failed", "n/a"
    )
    .into_diagnostic()?;
    // Grouped, because the group is the answer to the reader's next question.
    // A parser row and a formatter row that failed send them to different files.
    let mut heading = None;
    for entry in tally
        .iter()
        .filter(|entry| entry.ok + entry.failed + entry.unanswered.len() > 0)
    {
        let subject = entry.invariant.subject();
        if heading != Some(subject) {
            writeln!(out, "   {}", subject.heading()).into_diagnostic()?;
            heading = Some(subject);
        }
        writeln!(
            out,
            "     {:<20}{:<8}{:>5}{:>8}{:>6}",
            entry.invariant.slug(),
            entry.result(),
            entry.ok,
            entry.failed,
            entry.unanswered.len()
        )
        .into_diagnostic()?;
        // A file the oracle could not be asked about is a different thing from
        // one that did not parse, and the number alone does not say which.
        for (why, count) in entry.reasons() {
            writeln!(out, "       n/a: {count} {why}").into_diagnostic()?;
            if let Some(hint) = crate::invariants::deparse::hint(why) {
                writeln!(out, "            {hint}").into_diagnostic()?;
            }
        }
    }

    // The per-file reports have scrolled away by now; a run over a directory
    // ends by saying which files to go back to.
    if violated > 0 && sources > 1 {
        writeln!(out).into_diagnostic()?;
        writeln!(out, "---- files with a violation").into_diagnostic()?;
        for (label, slugs) in &offenders {
            writeln!(out, "     {label}\t{}", slugs.join(" ")).into_diagnostic()?;
        }
    }

    // And which files nobody answered for. A corpus checked outside the tree it
    // was installed in is mostly this, so the list is cut where the violations
    // are not: a few hundred names is not a list anybody reads, and the count
    // above already said how many there were.
    if !unanswered_for.is_empty() && sources > 1 {
        /// How many of them are named before the list is cut. More than the
        /// few files named under each message above: this list is the one a
        /// reader goes back through, and twenty is a screen of it.
        const FILES_NAMED: usize = 20;
        let named = if verbose {
            unanswered_for.len()
        } else {
            FILES_NAMED.min(unanswered_for.len())
        };
        writeln!(out).into_diagnostic()?;
        writeln!(out, "---- files with an unanswered check").into_diagnostic()?;
        for (label, why) in &unanswered_for[..named] {
            writeln!(out, "     {label}\t{}", why.join(", ")).into_diagnostic()?;
        }
        if named < unanswered_for.len() {
            writeln!(
                out,
                "     … and {} more file(s); --verbose for all of them",
                unanswered_for.len() - named
            )
            .into_diagnostic()?;
        }
    }

    writeln!(out).into_diagnostic()?;
    writeln!(
        out,
        "---- checked {sources}, clean {}, violated {violated}{}",
        sources - violated,
        if skipped > 0 {
            format!(", not decodable {skipped}")
        } else {
            String::new()
        }
    )
    .into_diagnostic()?;

    if violated > 0 {
        return Ok(Exit::Failure);
    }
    Ok(Exit::Success)
}
