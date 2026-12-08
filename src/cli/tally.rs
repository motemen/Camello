//! What a check run adds up to: each invariant's count, each violation as
//! it is printed, and the messages that went unanswered, folded.

use super::*;

/// A message with its line numbers taken out, which is what makes two of them
/// the same message.
///
/// `Can't locate Foo.pm ... at input.pl line 4.` and the same sentence about
/// line 6 are one thing that is wrong with a tree, reported by two of its
/// files. The text printed is still the real one, from the file named with it.
pub(super) fn fold_key(message: &str) -> String {
    let mut key = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find("line ") {
        let (before, after) = rest.split_at(at + "line ".len());
        key.push_str(before);
        let digits = after
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(after.len());
        if digits > 0 {
            key.push('N');
        }
        rest = &after[digits..];
    }
    key.push_str(rest);
    key
}

/// The messages a run could not be answered with, folded.
///
/// Grouped by the text with its line numbers taken out ([`fold_key`]), because
/// that is what makes them the same message:
/// a tree checked away from where it was installed answers `Can't locate ... in
/// @INC` for every file in it, and the reader needs that sentence once, whole,
/// with a count and somewhere to start looking.
#[derive(Default)]
pub(super) struct Messages {
    pub(super) groups: Vec<Group>,
    /// Where each (invariant, reason, message) already sits in `groups`.
    pub(super) seen:
        std::collections::HashMap<(&'static str, crate::invariants::Reason, String), usize>,
}

pub(super) struct Group {
    pub(super) slug: &'static str,
    pub(super) why: crate::invariants::Reason,
    pub(super) message: String,
    pub(super) files: Vec<String>,
}

impl Messages {
    pub(super) fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub(super) fn record(&mut self, unanswered: &crate::invariants::Unanswered, label: &str) {
        let key = (
            unanswered.invariant.slug(),
            unanswered.why,
            fold_key(&unanswered.detail),
        );
        let index = *self.seen.entry(key).or_insert_with(|| {
            self.groups.push(Group {
                slug: unanswered.invariant.slug(),
                why: unanswered.why,
                message: unanswered.detail.clone(),
                files: Vec::new(),
            });
            self.groups.len() - 1
        });
        self.groups[index].files.push(label.to_string());
    }

    /// The distinct messages, most files first; a few of them unless asked for
    /// all, since the tail of this list is usually the same story once more.
    pub(super) fn report(&self, out: &mut impl Write, verbose: bool) -> Result<()> {
        /// How many distinct messages are worth reading before the reader knows
        /// what kind of run this was.
        const SHOWN: usize = 3;
        /// And how many of the files that got one, before the list is a corpus.
        const NAMED: usize = 3;

        let mut order: Vec<&Group> = self.groups.iter().collect();
        order.sort_by_key(|group| std::cmp::Reverse(group.files.len()));
        let shown = if verbose {
            order.len()
        } else {
            SHOWN.min(order.len())
        };

        for group in &order[..shown] {
            let files = group.files.len();
            writeln!(
                out,
                "     {} ({}), {}",
                group.why,
                group.slug,
                plural(files, "file")
            )
            .into_diagnostic()?;
            for line in group.message.lines() {
                writeln!(out, "     {line}").into_diagnostic()?;
            }
            let named = if verbose { files } else { NAMED.min(files) };
            for file in &group.files[..named] {
                writeln!(out, "         {file}").into_diagnostic()?;
            }
            if named < files {
                writeln!(out, "         … and {} more", files - named).into_diagnostic()?;
            }
        }

        if shown < order.len() {
            let rest: usize = order[shown..].iter().map(|group| group.files.len()).sum();
            writeln!(
                out,
                "     … and {} more message(s) over {rest} file(s); --verbose for all of them",
                order.len() - shown
            )
            .into_diagnostic()?;
        }
        Ok(())
    }
}

/// How one invariant came out over a run: asked and passed, asked and failed,
/// or asked and unanswerable, with the reasons it went unanswered.
pub(super) struct Tally {
    pub(super) invariant: crate::invariants::Invariant,
    pub(super) ok: usize,
    pub(super) failed: usize,
    pub(super) unanswered: Vec<crate::invariants::Reason>,
}

impl Tally {
    /// The one word the reader is looking for. A row with nothing but
    /// unanswered files is neither a pass nor a failure, and says so.
    pub(super) fn result(&self) -> &'static str {
        if self.failed > 0 {
            "FAIL"
        } else if self.ok > 0 {
            "ok"
        } else {
            "n/a"
        }
    }

    /// Why the unanswered ones went unanswered, most common first. Silent when
    /// there is one reason and it is the ordinary one, which is a parse failure
    /// the table has already reported on its own row.
    pub(super) fn reasons(&self) -> Vec<(crate::invariants::Reason, usize)> {
        let mut counted: Vec<(crate::invariants::Reason, usize)> = Vec::new();
        for &why in &self.unanswered {
            match counted.iter_mut().find(|(seen, _)| *seen == why) {
                Some((_, count)) => *count += 1,
                None => counted.push((why, 1)),
            }
        }
        if counted.len() == 1 && counted[0].0 == crate::invariants::Reason::NoCleanParse {
            return Vec::new();
        }
        counted.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        counted
    }
}

/// One violation, in the shape the report gives it: the line that names it, and
/// the evidence under it unless the reader asked for less.
pub(super) fn write_violation(
    out: &mut impl Write,
    label: &str,
    violation: &crate::invariants::Violation,
    quiet: bool,
) -> Result<()> {
    writeln!(
        out,
        "{label}\t{}\t{}",
        violation.invariant.slug(),
        violation.summary
    )
    .into_diagnostic()?;
    if !quiet {
        for line in violation.detail.lines() {
            writeln!(out, "    {line}").into_diagnostic()?;
        }
    }
    Ok(())
}
