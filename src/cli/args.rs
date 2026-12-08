//! The command line's shape: the commands, their flags, and how a flag's
//! text becomes the value a command runs with.

use super::*;

#[derive(Parser)]
#[command(name = "camello")]
#[command(about = "Formats Perl source code")]
#[command(version = env!("CAMELLO_VERSION"))]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Format Perl code
    #[command(mut_arg("jobs", |arg| arg.help(
        "How many files to format at once (default: one per core)"
    )))]
    Format {
        /// Files or directories to format (reads from stdin if not provided)
        #[arg(help = "Files or directories to format (recursive; stdin if omitted)")]
        paths: Vec<PathBuf>,

        /// Perl code to format
        #[arg(
            short,
            long = "eval",
            help = "Perl code to format",
            conflicts_with_all = ["paths", "eval_escape"]
        )]
        eval: Option<String>,

        /// Perl code to format with escape sequence interpretation
        #[arg(
            short = 'E',
            long = "eval-escape",
            help = "Perl code to format with escape sequence interpretation (\\n becomes newline)",
            conflicts_with_all = ["paths", "eval"]
        )]
        eval_escape: Option<String>,

        /// Check if file is already formatted without making changes
        #[arg(long, help = "Check if file is already formatted")]
        check: bool,

        // Formatting a file writes it: that is what the command is for, and
        // what a tree of them leaves nowhere else to put. So this asks for what
        // already happens, and does nothing. It stays because it is what the
        // hand types, and because saying so is better than an error about an
        // unknown flag.
        #[arg(
            short = 'w',
            long = "write",
            help = "Overwrite the input files with the formatted result (default)",
            requires = "paths",
            conflicts_with_all = ["check", "output"]
        )]
        write: bool,

        #[command(flatten)]
        walk: WalkArgs,

        #[command(flatten)]
        jobs: JobsArg,

        /// Deprecated, and does nothing: a source that does not parse is
        /// reported and left alone whether or not it is given.
        #[arg(long = "stop-on-first-error", hide = true)]
        stop_on_first_error: bool,

        /// Name every file that differs, instead of only counting them
        #[arg(
            short = 'l',
            long = "list-different",
            help = "Name every file that was (or would be) reformatted, one path per line"
        )]
        list_different: bool,

        // The one way to say "do not overwrite it": name somewhere else, or `-`
        // for standard output. One source at a time, since a tree has no single
        // place to go.
        #[arg(
            short,
            long,
            value_name = "PATH",
            conflicts_with = "check",
            help = "Write the result here instead of over the input; - for standard output"
        )]
        output: Option<PathBuf>,

        #[command(flatten)]
        encoding: EncodingArg,

        #[command(flatten)]
        layout: LayoutArgs,
    },
    /// Report what the code says about itself: the lint rules, and
    /// undeclared, unused and shadowed lexicals; with `--types`, what the type
    /// annotations add
    ///
    /// Without `--types` nothing reported rests on a guess at a value's type.
    /// With it, the annotations Perl code already carries — `has ... isa =>
    /// 'Str'`, `args my $x => 'Int'`, `Class::Accessor::Typed` — are read as
    /// declarations, and a `Returns:` comment annotates a sub's result. Any
    /// code can be turned off with `--disable`.
    Check {
        #[command(flatten)]
        args: CheckArgs,
    },
    /// Speak the Language Server Protocol over standard input and output
    ///
    /// One binary, no separate executable to find or version-match: a client
    /// configures the command `camello lsp` and is done. What it answers is
    /// the checker's diagnostics as you type, the inferred type and a sub's
    /// signature on hover, the methods a receiver's class actually has on
    /// `->`, an outline, go-to-definition, and whole-file formatting
    /// (`docs/lsp.md`).
    ///
    /// Visible in `--help`, unlike `dev`: it is a user-facing entry point,
    /// and hidden discoverability helps nobody.
    Lsp,
    /// Developer tools (hidden): not an interface to depend on
    ///
    /// Everything here exists to work on camello itself — asking the invariants
    /// of arbitrary code, looking at a tree. `format` is the interface; these
    /// are the tools, in the sense of `go tool`, and they may change shape
    /// without notice.
    #[command(hide = true)]
    Dev {
        #[command(subcommand)]
        command: DevCommands,
    },
}

#[derive(Subcommand)]
pub enum DevCommands {
    /// Dump parsed AST structure
    Dump {
        /// Path to the Perl file to parse and dump (reads from stdin if not provided)
        #[arg(help = "Path to the Perl file (reads from stdin if not provided)")]
        path: Option<PathBuf>,

        /// Perl code to parse and dump
        #[arg(
            short,
            long = "eval",
            help = "Perl code to parse and dump",
            conflicts_with_all = ["path", "eval_escape"]
        )]
        eval: Option<String>,

        /// Perl code to parse and dump with escape sequence interpretation
        #[arg(
            short = 'E',
            long = "eval-escape",
            help = "Perl code to parse and dump with escape sequence interpretation (\\n becomes newline)",
            conflicts_with_all = ["path", "eval"]
        )]
        eval_escape: Option<String>,

        /// Quiet mode: suppress output on success
        #[arg(
            short = 'q',
            long = "quiet",
            help = "Quiet mode: suppress output on success"
        )]
        quiet: bool,

        /// Very quiet mode: suppress all output
        #[arg(
            short = 'Q',
            long = "very-quiet",
            help = "Very quiet mode: suppress all output"
        )]
        very_quiet: bool,

        /// Stop dumping after the first parse error is reported
        #[arg(
            long = "stop-on-first-error",
            help = "Stop after reporting the first parse error"
        )]
        stop_on_first_error: bool,

        #[command(flatten)]
        encoding: EncodingArg,
    },
    /// Ask the formatter's invariants of arbitrary Perl
    ///
    /// A fixture has an expected output and is checked against it. Code taken
    /// off a disk has none, and these are the questions that can still be asked
    /// of it: does the string content survive, do the comments survive, does a
    /// second pass change anything. This is how a defect gets found before
    /// anyone knows what the right output would have been.
    Check {
        /// Files or directories to check (reads from stdin if not provided)
        #[arg(help = "Files or directories to check (recursive; stdin if omitted)")]
        paths: Vec<PathBuf>,

        #[command(flatten)]
        jobs: JobsArg,

        /// Only report these invariants (comma-separated slugs)
        #[arg(
            long,
            value_name = "SLUG,...",
            value_delimiter = ',',
            value_parser = invariant,
            help = "Only report these invariants; --list-invariants prints the slugs"
        )]
        only: Option<Vec<crate::invariants::Invariant>>,

        /// List the invariants and exit
        #[arg(long, help = "List the invariants and exit")]
        list_invariants: bool,

        #[command(flatten)]
        verbosity: VerbosityArgs,

        #[command(flatten)]
        walk: WalkArgs,

        #[command(flatten)]
        encoding: EncodingArg,
    },

    /// Ask perl whether the formatter's output is the same program
    ///
    /// The invariants under `check` are what camello can assert about itself,
    /// which is also the limit of what they can see: a token stream says the
    /// same tokens came out in the same order, not that a comment stayed out of
    /// a replacement string. perl can say it, by reading both programs back.
    ///
    /// Its own command rather than a flag on `check`, because asking runs perl
    /// over the file, and `perl -c` runs that file's BEGIN blocks — arbitrary
    /// code out of somebody's corpus. That is a thing to type on purpose.
    #[command(
        mut_arg("jobs", |arg| arg.help(
            "How many files to ask about at once (default: one per core)"
        )),
        mut_arg("verbose", |arg| arg.help(
            "Every message a file could not be answered with, and every file it came from"
        ))
    )]
    PerlDeparse {
        /// Files or directories to ask about (reads from stdin if not provided)
        #[arg(help = "Files or directories to ask about (recursive; stdin if omitted)")]
        paths: Vec<PathBuf>,

        #[command(flatten)]
        jobs: JobsArg,

        #[command(flatten)]
        verbosity: VerbosityArgs,

        #[command(flatten)]
        walk: WalkArgs,

        #[command(flatten)]
        encoding: EncodingArg,
    },

    /// Normalise a B::Deparse listing on stdin the way perl-deparse compares
    /// two
    ///
    /// For `scripts/perl-check`, which runs perl under a context of its own
    /// and compares the listings by the same rule.
    DeparseNormalize,

    /// Build the language server's workspace index over a corpus, and say what
    /// it cost
    ///
    /// The corpus bar of `docs/lsp.md`: how many files the walk read, how long
    /// it took, and how much memory the `FileDecls`-only residency actually
    /// costs — the design assumes that fits a large repository comfortably, and
    /// this is what turns the assumption into a number. `--edits` adds the
    /// other bar: N decl-diff-clean edits to one file, which is what the
    /// 300 ms debounce is to be compared against.
    Index {
        /// Directories to index
        #[arg(help = "Directories to index (recursive)")]
        paths: Vec<PathBuf>,

        /// Time an edit loop over this file after indexing
        #[arg(
            long,
            value_name = "N",
            help = "After indexing, retype one file N times and time the loop"
        )]
        edits: Option<usize>,

        /// The file the edit loop retypes (default: the first indexed file)
        #[arg(
            long,
            value_name = "PATH",
            requires = "edits",
            help = "Which file the edit loop retypes"
        )]
        edit_file: Option<PathBuf>,

        /// Read and write the declaration cache
        #[arg(
            long,
            help = "Use the declaration cache; the default is a cold start, which is \
                    what measures the pass rather than the disk"
        )]
        cache: bool,
    },
}

/// What a directory is walked for and what it leaves out, on every command
/// that walks one.
#[derive(clap::Args, Debug, Clone)]
pub struct WalkArgs {
    /// File extensions to walk into when given a directory
    #[arg(
        long,
        value_name = "EXT,...",
        value_delimiter = ',',
        value_parser = listed,
        default_values_t = camello_sema::workspace::EXTENSIONS.iter().map(|extension| extension.to_string()),
        help = "Extensions to consider when walking a directory"
    )]
    pub extensions: Vec<String>,

    /// Leave out what matches, relative to the working directory
    #[arg(
        long,
        value_name = "GLOB",
        help = "Leave out paths matching this gitignore pattern, even when named (repeatable)"
    )]
    pub exclude: Vec<String>,

    /// Read neither .gitignore nor .camelloignore
    #[arg(
        long = "no-ignore",
        help = "Do not read .gitignore or .camelloignore (--exclude still applies)"
    )]
    pub no_ignore: bool,
}

impl WalkArgs {
    /// The Perl files under every path, each named path checked against what
    /// is left out first.
    ///
    /// A path somebody named and the rules leave out is said so on stderr,
    /// in the words a source left alone for a parse error is: a name typed
    /// and silently skipped reads as a name formatted.
    pub(crate) fn collect(&self, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
        // An empty item — a trailing comma — names nothing, rather than the
        // empty extension of a file whose name ends in `.`.
        let extensions: Vec<&str> = self
            .extensions
            .iter()
            .map(String::as_str)
            .filter(|extension| !extension.is_empty())
            .collect();
        let ignore = self.ignore()?;
        let mut files = Vec::new();
        for path in paths {
            collect_perl_files(path, &extensions, &ignore, &mut files)?;
        }
        Ok(files)
    }

    pub(crate) fn ignore(&self) -> Result<camello_sema::workspace::Ignore> {
        let base = std::env::current_dir().into_diagnostic()?;
        camello_sema::workspace::Ignore::new(&base, &self.exclude, !self.no_ignore)
            .into_diagnostic()
    }
}

/// `-j`, on every command that works on many files at once.
///
/// The help says what `check` does to them; a command that does something
/// else says so with `mut_arg("jobs", ...)`.
#[derive(clap::Args, Debug, Clone)]
pub struct JobsArg {
    /// How many files to work on at once
    #[arg(
        short = 'j',
        long,
        value_name = "N",
        help = "How many files to check at once (default: one per core)"
    )]
    pub jobs: Option<usize>,
}

/// `--encoding`, on every command that reads a source.
#[derive(clap::Args, Debug, Clone)]
pub struct EncodingArg {
    /// Encodings a source may be in, tried in order
    #[arg(
        long,
        value_name = "NAME,...",
        value_parser = Encodings::from_arg,
        help = "Encodings to try, in order, until one reads the file (default: utf-8)"
    )]
    pub(crate) encoding: Option<Encodings>,
}

/// `-q` and `-v`, on the commands that report violations with their evidence.
///
/// The help for `-v` says what a check leaves unanswered; a command that asks
/// something else says so with `mut_arg("verbose", ...)`.
#[derive(clap::Args, Debug, Clone)]
pub struct VerbosityArgs {
    /// One line per violation, without the evidence
    #[arg(short, long, help = "One line per violation, without the evidence")]
    pub quiet: bool,

    /// Every unanswered file and every message, not a few of each
    #[arg(
        short,
        long,
        conflicts_with = "quiet",
        help = "Every message a check could not be answered with, and every file it \
                came from"
    )]
    pub verbose: bool,
}

/// What `check` takes.
#[derive(clap::Args, Debug, Clone)]
pub struct CheckArgs {
    /// Files or directories to check (`[check] lib` from camello.toml, else
    /// stdin, if not provided)
    #[arg(
        help = "Files or directories to check (recursive; `[check] lib` from camello.toml, else stdin, if omitted)"
    )]
    pub paths: Vec<PathBuf>,

    /// The severity that makes the run fail
    // No clap default, for the reason `min_severity` has none: `--error-on
    // error` typed over a `camello.toml` that says `warning` is a choice, and
    // a default spelled the same way would be read as one.
    #[arg(
        long = "error-on",
        value_name = "SEVERITY",
        value_parser = severity(),
        help = "Exit 1 when anything at or above this severity was reported [default: error]",
        long_help = "Exit 1 when anything at or above this severity was reported\n\n[default: error]"
    )]
    pub error_on: Option<camello_sema::Severity>,

    /// The quietest severity worth printing
    // No clap default, so that "the flag was not typed" is a state this can
    // see rather than guess at: `--min-severity warning` is a thing somebody
    // chose, and the default that happens to agree with it is not.
    #[arg(
        long = "min-severity",
        value_name = "SEVERITY",
        value_parser = severity(),
        help = "Print nothing below this severity (`info` for the advice too) [default: warning]",
        long_help = "Print nothing below this severity (`info` for the advice too)\n\n[default: warning]"
    )]
    pub min_severity: Option<camello_sema::Severity>,

    #[command(flatten)]
    pub walk: WalkArgs,

    #[command(flatten)]
    pub jobs: JobsArg,

    #[command(flatten)]
    pub encoding: EncodingArg,

    /// Directories holding stub `.pm` files, which shadow the real modules
    #[arg(
        long,
        value_name = "DIR,...",
        value_delimiter = ',',
        value_parser = listed_path,
        help = "Directories of stub modules; a stub shadows the real module's declarations"
    )]
    pub stubs: Vec<PathBuf>,

    /// The include path to resolve dependencies against
    #[arg(
        long,
        value_name = "DIR,...",
        value_delimiter = ',',
        value_parser = listed_path,
        help = "Where to look for a `use`d module (default: the @INC of the perl on PATH)"
    )]
    pub inc: Option<Vec<PathBuf>>,

    /// Where the declaration cache lives
    #[arg(
        long,
        value_name = "DIR",
        help = format!(
            "Where to cache dependency declarations (default: {})",
            camello_sema::resolve::CACHE_DIR
        )
    )]
    pub cache_dir: Option<PathBuf>,

    /// Read every dependency afresh
    #[arg(long, help = "Do not read or write the declaration cache")]
    pub no_cache: bool,

    /// How to print the diagnostics
    #[arg(
        long,
        value_name = "FORMAT",
        value_enum,
        default_value_t = crate::check::Format::Text,
        help = "How to print the diagnostics"
    )]
    pub format: crate::check::Format,

    /// Codes to leave unreported
    #[arg(
        long,
        value_name = "CODE,...",
        value_delimiter = ',',
        value_parser = code,
        help = "Diagnostic codes to leave unreported, on top of camello.toml"
    )]
    pub disable: Vec<Option<camello_sema::Code>>,

    /// Report what rests on types: arity, type mismatches, unknown keys and
    /// methods, `Maybe` dereferences and the annotations themselves
    #[arg(
        long,
        help = "Report what rests on types too: arity, type-mismatch, unknown-method, maybe-deref, ..."
    )]
    pub types: bool,

    /// Report a public sub that says nothing about its own shape
    #[arg(
        long,
        help = "Report a public sub with no signature, `args` list or `Returns:` (implies --types)"
    )]
    pub strict_annotations: bool,

    /// Where camello.toml lives
    #[arg(
        long,
        value_name = "DIR",
        help = "Where to look for camello.toml (default: the working directory)"
    )]
    pub config_dir: Option<PathBuf>,

    /// Ignore camello.toml
    #[arg(long, help = "Do not read camello.toml")]
    pub no_config: bool,

    /// Report a repeated diagnostic about one name once
    #[arg(
        long,
        help = "Report each diagnostic about one name once per file, with how many places it was \
                found"
    )]
    pub group: bool,

    /// List the subs whose `Returns:` and body disagree, instead of checking
    #[arg(
        long = "returns-drift",
        help = "List subs whose written `Returns:` disagrees with what their body returns, \
                and check nothing else"
    )]
    pub returns_drift: bool,
}

impl CheckArgs {
    pub(super) fn into_request(self) -> Result<crate::check::Request> {
        // The file says what the project is; a flag says what this run is, so
        // the flag wins.
        let base = self.config_dir.as_deref().unwrap_or_else(|| Path::new("."));
        let config = if self.no_config {
            crate::config::Config::default()
        } else {
            crate::config::read(base)?
        };
        // A value the file could not read stops the run, as a file that does
        // not parse does: a project checked under rules nobody asked for is
        // worse than no check.
        let (mut check, problems) = config.check.resolve(base);
        if let Some(problem) = problems.into_iter().next() {
            return Err(miette::miette!("{problem}"));
        }

        // The flag says what this run is, the file says what the project is,
        // and the default is what nobody said.
        let error_on = self
            .error_on
            .or(check.error_on)
            .unwrap_or(camello_sema::Severity::Error);
        let quietest = self.min_severity.or(check.min_severity);
        let mut min_severity = quietest.unwrap_or(camello_sema::Severity::Warning);
        // What is dropped for being too quiet is dropped whole, exit status
        // included (`crate::check::Request::min_severity`), so a default that
        // outranks `--error-on` would answer 0 to a run that asked to fail on
        // the advice. Nobody chose that default over the flag they typed, so it
        // yields; a `min-severity` somebody did write down stands.
        if quietest.is_none() && min_severity > error_on {
            min_severity = error_on;
        }

        // The flags go into the settings in the settings' own vocabulary, so
        // that what the settings mean to the checker is said in one place
        // (`camello_sema::config::Resolved::options`).
        check.types |= self.types;
        check.strict_annotations |= self.strict_annotations;
        let mut disabled: Vec<camello_sema::Code> = self.disable.into_iter().flatten().collect();
        disabled.append(&mut check.disabled);
        check.disabled = disabled;
        let mut stubs = self.stubs;
        stubs.retain(|stub| !stub.as_os_str().is_empty());
        stubs.append(&mut check.stubs);
        check.stubs = stubs;

        // `lib` is what the project is: the paths to check when none are
        // typed, and roots for `use Foo` to resolve in either way, so that
        // `camello check t` finds `lib/Foo.pm` the way `camello lsp` does.
        let mut paths = self.paths;
        if paths.is_empty() && !check.lib.is_empty() {
            paths = check.lib.clone();
        }
        let mut project = check.project(crate::check::resolution_roots(&paths));
        let encodings = self.encoding.encoding.unwrap_or_default();
        let input = if paths.is_empty() {
            crate::check::Input::Stdin
        } else {
            crate::check::Input::Files(self.walk.collect(&paths)?)
        };
        project.cache_dir = if self.no_cache {
            None
        } else {
            Some(
                self.cache_dir
                    .unwrap_or_else(|| PathBuf::from(camello_sema::resolve::CACHE_DIR)),
            )
        };
        // No `--inc` asks the perl on PATH, once per run.
        project.inc = match self.inc {
            Some(mut inc) => {
                inc.retain(|dir| !dir.as_os_str().is_empty());
                inc
            }
            None => camello_sema::resolve::perl_inc(),
        };

        Ok(crate::check::Request {
            input,
            project,
            error_on,
            min_severity,
            format: self.format,
            jobs: self.jobs.jobs,
            encodings,
            returns_drift: self.returns_drift,
            group: self.group,
        })
    }
}

/// One item of a comma-separated flag, with the spaces around it gone:
/// `--extensions "pl, pm"` names `pm`, not ` pm`. An empty item stays empty,
/// for the flag to read as naming nothing.
fn listed(item: &str) -> std::result::Result<String, std::convert::Infallible> {
    Ok(item.trim().to_string())
}

/// [`listed`], as a directory.
fn listed_path(item: &str) -> std::result::Result<PathBuf, std::convert::Infallible> {
    Ok(PathBuf::from(item.trim()))
}

/// `--error-on` and `--min-severity`: a severity by the name diagnostics print
/// it under.
fn severity() -> impl clap::builder::TypedValueParser<Value = camello_sema::Severity> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(
        [
            camello_sema::Severity::Error,
            camello_sema::Severity::Warning,
            camello_sema::Severity::Info,
        ]
        .map(camello_sema::Severity::as_str),
    )
    .map(|name: String| camello_sema::Severity::parse(&name).expect("one of the names offered"))
}

/// One code of `--disable`, or `None` for an empty item.
fn code(item: &str) -> std::result::Result<Option<camello_sema::Code>, String> {
    let item = item.trim();
    if item.is_empty() {
        return Ok(None);
    }
    camello_sema::Code::parse(item)
        .map(Some)
        .ok_or_else(|| format!("unknown diagnostic code `{item}`"))
}

/// The formatter's options, as command-line flags.
///
/// Every knob in `FormatterOptions` is reachable from the command line, not
/// only from the library — including `max_alignment_padding`, which is a guard
/// against one long line pushing a whole group across the screen.
///
/// Hidden, all of them, for the reason the `dev` namespace is: what camello
/// answers is "how is this written", and a formatter that answers it four ways
/// depending on the flags has not answered it. They exist so that a question
/// about the layout can be *asked* — of a fixture, in a bug report — and they
/// may change with the layout they describe.
#[derive(clap::Args, Debug, Clone)]
pub struct LayoutArgs {
    /// Spaces per indent level
    #[arg(
        long,
        value_name = "N",
        hide = true,
        help = "Spaces per indent level (default: 4)"
    )]
    pub indent_width: Option<usize>,

    /// Minimum spaces between code and a trailing comment
    #[arg(
        long,
        value_name = "N",
        hide = true,
        help = "Minimum spaces before a trailing comment (default: 4)"
    )]
    pub min_spaces_before_comment: Option<usize>,

    /// Space inside flat `[...]` / `{...}` literals
    #[arg(
        long,
        value_name = "STYLE",
        hide = true,
        help = "Inside of [...] and {...} literals: tight, standard (space unless \
                the contents are a single simple term; default), or loose (always \
                a space)"
    )]
    pub delimiter_spacing: Option<DelimiterSpacingArg>,

    /// Cap on the spaces vertical alignment may insert; 0 disables alignment
    #[arg(
        long,
        value_name = "N",
        hide = true,
        help = "Maximum alignment padding, 0 to disable alignment (default: 64)"
    )]
    pub max_alignment_padding: Option<usize>,

    /// Keep a one-statement `map`/`sub`/`do` block on one line
    #[arg(
        long,
        hide = true,
        help = "Never keep a one-statement map/sub/do block on one line"
    )]
    pub no_single_line_blocks: bool,

    /// Line up the import lists of a run of `use` — or of `no` — lines
    #[arg(
        long,
        hide = true,
        help = "Line up the import lists of consecutive use (or no) statements"
    )]
    pub align_use_imports: bool,
}

/// `DelimiterSpacing`, spelled for clap. The library enum stays clap-free.
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum DelimiterSpacingArg {
    Tight,
    Standard,
    Loose,
}

impl From<DelimiterSpacingArg> for DelimiterSpacing {
    fn from(arg: DelimiterSpacingArg) -> Self {
        match arg {
            DelimiterSpacingArg::Tight => DelimiterSpacing::Tight,
            DelimiterSpacingArg::Standard => DelimiterSpacing::Standard,
            DelimiterSpacingArg::Loose => DelimiterSpacing::Loose,
        }
    }
}

impl LayoutArgs {
    pub(super) fn to_options(&self) -> FormatterOptions {
        let defaults = FormatterOptions::default();
        FormatterOptions {
            indent_width: self.indent_width.unwrap_or(defaults.indent_width),
            min_spaces_before_comment: self
                .min_spaces_before_comment
                .unwrap_or(defaults.min_spaces_before_comment),
            max_alignment_padding: self
                .max_alignment_padding
                .unwrap_or(defaults.max_alignment_padding),
            allow_single_line_blocks: !self.no_single_line_blocks,
            delimiter_spacing: self
                .delimiter_spacing
                .map_or(defaults.delimiter_spacing, Into::into),
            align_use_imports: self.align_use_imports,
        }
    }
}
