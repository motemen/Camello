//! `camello check`: running the checker over paths and
//! saying what it found (`docs/typecheck.md`).
//!
//! One diagnostic per line, in `path:line:col: severity: message` form, sorted
//! by file and then by position, and an exit status of 1 when anything at or
//! above `--error-on` was reported. That shape is chosen for the first
//! consumer, which is CI: it is what `grep` and an editor's error parser both
//! already understand.

use std::path::{Path, PathBuf};

use camello_sema::{Code, Diagnostic, LineIndex, Options, Position, Severity};
use miette::Result;

use crate::Exit;

/// How the diagnostics are printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// `path:line:col: severity: message [code]`, one per line.
    Text,
    /// One JSON array, for tooling.
    Json,
}

/// What one run of `check` was asked for.
pub struct Request {
    pub paths: Vec<PathBuf>,
    /// The files to check, already collected from `paths`.
    pub input: Input,
    /// `[check] lib`: directories that are the project's own, and so roots
    /// for `use Foo` to resolve in even when the run was pointed elsewhere.
    pub lib: Vec<PathBuf>,
    pub error_on: Severity,
    /// The quietest severity worth printing. What it drops is dropped whole:
    /// it is not counted in the summary and it does not decide the exit
    /// status, because a diagnostic nobody was shown is not one to fail on.
    ///
    /// Which is why `camello check`'s default of `warning` yields to an
    /// `--error-on` below it (`crate::cli`): a default that silently made the
    /// flag vacuous would answer 0 to a run that asked to fail.
    pub min_severity: Severity,
    pub format: Format,
    pub jobs: Option<usize>,
    /// What a file's bytes are tried as, in order.
    pub(crate) encodings: crate::source::Encodings,
    /// Directories of stub modules, which shadow the real ones.
    pub stubs: Vec<PathBuf>,
    /// The include path, or `None` for "ask the perl on PATH".
    pub inc: Option<Vec<PathBuf>>,
    /// Where the declaration cache lives, or `None` for no cache.
    pub cache_dir: Option<PathBuf>,
    /// What this project's own modules stand in for.
    pub dialect: camello_sema::annotate::Dialect,
    pub options: Options,
    /// List the subs whose written `Returns:` and body disagree, and check
    /// nothing else (`docs/return-inference.md`, "Drift").
    pub returns_drift: bool,
    /// Report a diagnostic about one name once per file, with a count.
    pub group: bool,
}

/// Where the sources come from.
pub enum Input {
    /// No path was named: one source, on standard input.
    Stdin,
    /// The files found under the named paths. Empty when the paths held none.
    Files(Vec<PathBuf>),
}

/// `--returns-drift`: every sub whose written `Returns:` and whose body say
/// different things, one per line.
///
/// The same `path:line:col:` shape the diagnostics use, because the consumer
/// is the same — an editor's error parser, or a person with `grep`. Exit 1
/// when anything was found, so a CI step can hold a codebase to its own
/// annotations.
fn report_drift(
    analysis: &camello_sema::Analysis,
    roots: &[PathBuf],
    request: &Request,
    read: impl Fn(&Path) -> Option<String> + Sync,
) -> Exit {
    let mut drifted = analysis.returns_drift(roots, request.jobs, &read);
    drifted.sort_by(|left, right| {
        (left.file, left.range.start()).cmp(&(right.file, right.range.start()))
    });
    for drift in &drifted {
        let Some(entry) = analysis.program().file(drift.file) else {
            continue;
        };
        let path = entry.path.display().to_string();
        let (line, column) = match read(&entry.path) {
            Some(source) => {
                let index = LineIndex::new(&source);
                let position = index.position(&source, usize::from(drift.range.start()));
                (position.line, position.column)
            }
            None => (1, 1),
        };
        println!(
            "{path}:{line}:{column}: {}::{}: `Returns:` says {}, the body says {}",
            drift.package,
            drift.name,
            written_halves(&drift.written),
            written_halves(&drift.body),
        );
    }
    let count = drifted.len();
    let files = plural(roots.len(), "file");
    if count == 0 {
        println!("no drift in {files}");
        return Exit::Success;
    }
    println!(
        "{} whose `Returns:` and body disagree, in {files}",
        plural(count, "sub")
    );
    Exit::Failure
}

/// `--group`: one report per `(code, subject)`, the first one, with how many
/// places it stood for.
///
/// The subject is the code the diagnostic is about — a variable, but as often
/// `$obj->rows` or `$self->{cfg}{db}`, which is why it is the *written
/// expression* and not a name. It arrives with its whitespace already
/// squeezed out, so `f( $x )` and `f($x)` are one subject.
///
/// A diagnostic with no subject is never grouped: it is about a declaration
/// or a call site rather than about a value, and there is only one of it.
fn grouped(diagnostics: &[Diagnostic]) -> Vec<(&Diagnostic, usize)> {
    let mut seen: std::collections::HashMap<(Code, &str), usize> = std::collections::HashMap::new();
    let mut shown: Vec<(&Diagnostic, usize)> = Vec::new();
    for diagnostic in diagnostics {
        let Some(subject) = diagnostic.subject.as_deref() else {
            shown.push((diagnostic, 1));
            continue;
        };
        match seen.entry((diagnostic.code, subject)) {
            std::collections::hash_map::Entry::Occupied(at) => shown[*at.get()].1 += 1,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(shown.len());
                shown.push((diagnostic, 1));
            }
        }
    }
    shown
}

/// `1 file`, `2 files`: a count and its noun, read as English.
pub(crate) fn plural(count: usize, noun: impl std::fmt::Display) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// The two halves of a `Returns:`, as `Returns:` writes them.
fn written_halves(returns: &camello_sema::annotate::Returns) -> String {
    let scalar = (!returns.scalar.is_unknown()).then(|| returns.scalar.to_string());
    let list = returns.list.written();
    match (scalar, list) {
        (Some(scalar), Some(list)) => format!("`{scalar}`, `{list}`"),
        (Some(scalar), None) => format!("`{scalar}`"),
        (None, Some(list)) => format!("`{list}`"),
        (None, None) => "nothing".to_string(),
    }
}

/// What one file answered.
struct FileReport {
    path: String,
    source: String,
    diagnostics: Vec<Diagnostic>,
    /// A file the parser had something to say about is left alone, the way
    /// `format` leaves it alone: a tree camello could not build is not one to
    /// report scope errors from.
    parse_errors: Vec<camello_syntax::parse::event::Diagnostic>,
}

/// A file the run could not read, and why.
struct Unreadable {
    path: PathBuf,
    reason: String,
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.reason)
    }
}

/// Run the checker, print what it found, and say how the run came out.
///
/// The status is the interface here — a CI step reads it and nothing else —
/// so [`Exit::Failure`] is anything at or above `--error-on`.
pub fn run(request: &Request) -> Result<Exit> {
    let encodings = &request.encodings;

    let files: Vec<(PathBuf, Option<String>)> = match &request.input {
        Input::Stdin => {
            // Standard input has no path, so it reports as `<stdin>`.
            let (source, name, _) = crate::source::read_source(None, None, None, encodings)?;
            vec![(PathBuf::from(name), Some(source))]
        }
        Input::Files(paths) => paths.iter().map(|path| (path.clone(), None)).collect(),
    };

    // Two phases (`docs/typecheck.md`, "Data flow"): every file's declarations
    // first, so that a call in the first file can see a sub declared in the
    // last, and the bodies afterwards. A file is parsed once in each phase
    // rather than held between them — a rowan tree is not `Send`, and a corpus
    // the size of @INC would be a lot of trees to keep.
    let declared = camello_sema::workspace::in_parallel(&files, request.jobs, |(path, inline)| {
        let source = read_one(path, inline.as_deref(), encodings)?;
        let parsed = camello_syntax::parse::parse(&source);
        Ok::<_, Unreadable>(camello_sema::decl::declare_in(
            &parsed.syntax(),
            &request.dialect,
        ))
    });

    let inc = match &request.inc {
        Some(inc) => inc.clone(),
        None => camello_sema::resolve::perl_inc(),
    };
    let cache = match &request.cache_dir {
        Some(directory) => camello_sema::resolve::Cache::new(Some(directory.clone())),
        None => camello_sema::resolve::Cache::disabled(),
    };
    let mut analysis = camello_sema::Analysis::new()
        .with_resolver(
            camello_sema::resolve::Resolver::new(
                resolution_roots(request),
                request.stubs.clone(),
                inc,
            ),
            cache,
        )
        .with_dialect(request.dialect.clone());
    for ((path, _), decls) in files.iter().zip(declared) {
        if let Ok(decls) = decls {
            analysis.add(path, decls, true);
        }
    }
    analysis.resolve_dependencies();
    // The declaration phase is closed: a type library read anywhere in the run
    // now stands behind every annotation that named it.
    analysis.link();
    // And the returns a single file could not see are filled in over the whole
    // graph (`docs/return-inference.md`, "Tier 2"). Between `link` and the
    // per-file pass, because what it installs is what that pass reads at every
    // call site. Its rounds parse the bodies again — the honest cost of the
    // feature, and the reason the files checked are what it is given rather
    // than everything the resolver dragged in.
    let checked: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    let inline: std::collections::HashMap<&Path, &str> = files
        .iter()
        .filter_map(|(path, inline)| inline.as_deref().map(|text| (path.as_path(), text)))
        .collect();
    let read = |path: &Path| read_one(path, inline.get(path).copied(), encodings).ok();
    // Only a run that reports types needs them: without `--types` the walk
    // is half the run and changes no diagnostic it prints (DIAG-0).
    if request.options.types || request.returns_drift {
        analysis.infer_returns(&checked, request.jobs, read);
    } else {
        analysis.skip_return_inference();
    }

    if request.returns_drift {
        return Ok(report_drift(&analysis, &checked, request, read));
    }

    // A file the project marks generated contributed its declarations above
    // and is reported on by nothing (`docs/types.md`, OFF-3).
    let generated = camello_sema::workspace::Generated::default();
    let reports = camello_sema::workspace::in_parallel(&files, request.jobs, |(path, inline)| {
        let mut report = check_one(
            path,
            inline.as_deref(),
            encodings,
            &analysis,
            &request.options,
        );
        if inline.is_none() && generated.contains(path) {
            if let Ok(report) = &mut report {
                report.diagnostics.clear();
                report.parse_errors.clear();
            }
        }
        report
    });

    let mut counts = Counts::default();
    let mut unreadable = 0usize;
    let mut unparsed = 0usize;
    let mut out = Printer::new(request.format);
    for report in &reports {
        let report = match report {
            Ok(report) => report,
            Err(error) => {
                eprintln!("{error}");
                unreadable += 1;
                continue;
            }
        };
        let index = LineIndex::new(&report.source);
        let span = |start, end| {
            (
                index.position(&report.source, usize::from(start)),
                index.position(&report.source, usize::from(end)),
            )
        };
        if !report.parse_errors.is_empty() {
            for error in &report.parse_errors {
                out.parse_error(
                    &report.path,
                    span(error.range.start(), error.range.end()),
                    &error.message,
                );
            }
            unreadable += 1;
            unparsed += 1;
            continue;
        }
        let shown = if request.group {
            grouped(&report.diagnostics)
        } else {
            report.diagnostics.iter().map(|one| (one, 1)).collect()
        };
        for (diagnostic, count) in shown {
            if diagnostic.severity < request.min_severity {
                continue;
            }
            counts.add(diagnostic.severity, count);
            out.diagnostic(
                &report.path,
                span(diagnostic.range.start(), diagnostic.range.end()),
                diagnostic,
                count,
            );
        }
    }
    out.finish(&counts, files.len(), unreadable);

    // A parse error is an error whatever `--error-on` says: the file was not
    // checked at all, and a run that passes it would call it clean.
    if unparsed > 0 || counts.at_or_above(request.error_on) > 0 {
        return Ok(Exit::Failure);
    }
    Ok(Exit::Success)
}

/// The directories `use Foo` resolves in, each once, in the order given.
///
/// The directories the command was pointed at, plus what `[check] lib`
/// names; a file named on its own contributes the directory it is in, which
/// is what makes `camello check lib/Foo.pm` resolve `use Foo::Bar` next door,
/// and `lib` is what makes `camello check t` resolve it in `lib/`
/// (`docs/typecheck.md`, "Dependencies").
fn resolution_roots(request: &Request) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    request
        .paths
        .iter()
        .map(|path| {
            if path.is_dir() {
                path.clone()
            } else {
                path.parent().unwrap_or(Path::new(".")).to_path_buf()
            }
        })
        .chain(request.lib.iter().cloned())
        .filter(|root| seen.insert(root.clone()))
        .collect()
}

/// Where what a run found goes, in the form it was asked for.
enum Printer {
    /// Each line as it is found.
    Text,
    /// Gathered, and printed as one array at the end.
    Json(Vec<Entry>),
}

impl Printer {
    fn new(format: Format) -> Self {
        match format {
            Format::Text => Printer::Text,
            Format::Json => Printer::Json(Vec::new()),
        }
    }

    fn parse_error(&mut self, path: &str, (start, end): (Position, Position), message: &str) {
        match self {
            Printer::Text => println!(
                "{path}:{}:{}: parse error: {message}",
                start.line, start.column
            ),
            Printer::Json(entries) => entries.push(Entry::parse_error(path, start, end, message)),
        }
    }

    /// One diagnostic, standing for `count` places under `--group`.
    fn diagnostic(
        &mut self,
        path: &str,
        (start, end): (Position, Position),
        diagnostic: &Diagnostic,
        count: usize,
    ) {
        match self {
            Printer::Text => {
                let more = if count > 1 {
                    format!(" (and {} more like it)", count - 1)
                } else {
                    String::new()
                };
                println!(
                    "{path}:{}:{}: {}: {}{more} [{}]",
                    start.line,
                    start.column,
                    diagnostic.severity,
                    diagnostic.message,
                    diagnostic.code
                );
            }
            Printer::Json(entries) => entries.push(Entry {
                file: path.to_string(),
                line: start.line,
                column: start.column,
                end_line: end.line,
                end_column: end.column,
                severity: diagnostic.severity,
                code: EntryCode::Diagnostic(diagnostic.code),
                message: diagnostic.message.clone(),
                count: (count > 1).then_some(count),
            }),
        }
    }

    /// The text form's one line of totals, or the JSON form's whole array.
    fn finish(self, counts: &Counts, files: usize, unreadable: usize) {
        match self {
            Printer::Text => summarise(counts, files, unreadable),
            Printer::Json(entries) => println!(
                "{}",
                serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string())
            ),
        }
    }
}

fn read_one(
    path: &Path,
    inline: Option<&str>,
    encodings: &crate::source::Encodings,
) -> std::result::Result<String, Unreadable> {
    match inline {
        Some(text) => Ok(text.to_string()),
        None => match crate::source::read_source(Some(path), None, None, encodings) {
            Ok((source, _, _)) => Ok(source),
            Err(error) => Err(Unreadable {
                path: path.to_path_buf(),
                reason: error.to_string(),
            }),
        },
    }
}

fn check_one(
    path: &Path,
    inline: Option<&str>,
    encodings: &crate::source::Encodings,
    analysis: &camello_sema::Analysis,
    options: &Options,
) -> std::result::Result<FileReport, Unreadable> {
    let source = read_one(path, inline, encodings)?;
    let parsed = camello_syntax::parse::parse(&source);
    let parse_errors = parsed.diagnostics.clone();
    let diagnostics = if parse_errors.is_empty() {
        analysis.check(path, &parsed.syntax(), &source, options)
    } else {
        Vec::new()
    };
    Ok(FileReport {
        path: path.display().to_string(),
        source,
        diagnostics,
        parse_errors,
    })
}

/// One diagnostic, as `--format json` prints it.
///
/// Positions are one-based and columns count characters, which is what the
/// text form prints too; `end_line`/`end_column` are what an editor needs to
/// underline the span rather than the point.
#[derive(serde::Serialize)]
struct Entry {
    file: String,
    line: usize,
    column: usize,
    end_line: usize,
    end_column: usize,
    #[serde(serialize_with = "as_str")]
    severity: Severity,
    #[serde(serialize_with = "as_str")]
    code: EntryCode,
    message: String,
    /// How many places this stood for under `--group`; absent when it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<usize>,
}

/// What an entry's `code` names: a diagnostic's code, or a file that did not
/// parse, which has no [`Code`] because the checker never saw it.
#[derive(Clone, Copy)]
enum EntryCode {
    Diagnostic(Code),
    ParseError,
}

impl std::fmt::Display for EntryCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EntryCode::Diagnostic(code) => code.fmt(f),
            EntryCode::ParseError => f.write_str("parse-error"),
        }
    }
}

/// A field by the name the text form prints it under.
fn as_str<S: serde::Serializer>(
    value: &impl std::fmt::Display,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

impl Entry {
    /// A file the parser had something to say about is reported as itself, so
    /// that a tool reading the JSON is not told the file was clean.
    fn parse_error(path: &str, start: Position, end: Position, message: &str) -> Self {
        Entry {
            file: path.to_string(),
            line: start.line,
            column: start.column,
            end_line: end.line,
            end_column: end.column,
            severity: Severity::Error,
            code: EntryCode::ParseError,
            message: message.to_string(),
            count: None,
        }
    }
}

/// How many diagnostics of each severity a run printed.
#[derive(Debug, Default)]
struct Counts {
    info: usize,
    warning: usize,
    error: usize,
}

impl Counts {
    fn slot(&mut self, severity: Severity) -> &mut usize {
        match severity {
            Severity::Info => &mut self.info,
            Severity::Warning => &mut self.warning,
            Severity::Error => &mut self.error,
        }
    }

    fn add(&mut self, severity: Severity, count: usize) {
        *self.slot(severity) += count;
    }

    fn of(&self, severity: Severity) -> usize {
        match severity {
            Severity::Info => self.info,
            Severity::Warning => self.warning,
            Severity::Error => self.error,
        }
    }

    /// How many were at `floor` or louder: what `--error-on` fails a run on.
    fn at_or_above(&self, floor: Severity) -> usize {
        [Severity::Info, Severity::Warning, Severity::Error]
            .into_iter()
            .filter(|severity| *severity >= floor)
            .map(|severity| self.of(severity))
            .sum()
    }
}

/// One line at the end, the way `format` ends a tree with one.
///
/// Quiet when there is nothing to say: a clean run over a clean tree prints
/// the count and stops, and a run over one file prints nothing at all.
fn summarise(counts: &Counts, files: usize, unreadable: usize) {
    let total = counts.at_or_above(Severity::Info);
    if total == 0 && unreadable == 0 && files <= 1 {
        return;
    }
    let mut parts = Vec::new();
    for severity in [Severity::Error, Severity::Warning, Severity::Info] {
        let count = counts.of(severity);
        if count > 0 {
            parts.push(plural(count, severity));
        }
    }
    if unreadable > 0 {
        parts.push(format!("{unreadable} not checked"));
    }
    if parts.is_empty() {
        parts.push("nothing to report".to_string());
    }
    eprintln!("{} in {}", parts.join(", "), plural(files, "file"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--error-on` counts its own severity and every louder one.
    #[test]
    fn a_floor_counts_itself_and_everything_louder() {
        let mut counts = Counts::default();
        counts.add(Severity::Info, 4);
        counts.add(Severity::Warning, 2);
        counts.add(Severity::Error, 1);
        counts.add(Severity::Warning, 1);

        assert_eq!(counts.of(Severity::Warning), 3);
        assert_eq!(counts.at_or_above(Severity::Info), 8);
        assert_eq!(counts.at_or_above(Severity::Warning), 4);
        assert_eq!(counts.at_or_above(Severity::Error), 1);
    }
}
