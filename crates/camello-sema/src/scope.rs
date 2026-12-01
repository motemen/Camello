//! Lexical scopes, and the diagnostics that need nothing but them
//! (`docs/typecheck.md`, "Scopes").
//!
//! `my` is a declaration and `use strict` makes an undeclared name an error, so
//! unlike everything the type lattice says, this is *sound within a file*: a
//! name camello cannot see a declaration for is one perl cannot see a
//! declaration for either. Three things stop that soundness from turning into
//! noise, and each of them is a place a false positive would have come from:
//!
//! - **`strict` is read, not assumed.** Without it an undeclared name is a
//!   package variable and a legal program, so there is nothing to report. See
//!   [`StrictRegions`].
//! - **An element names its container.** `$h{k}` reads `%h` and `$a[0]` reads
//!   `@a`. Reading them as `$h` and `$a` would report every hash in the corpus.
//! - **Strings are scanned** ([`crate::interp`]), so `"hi $who"` is a use and
//!   `$who` is not reported unused.

use std::collections::HashMap;

use camello_syntax::ast::{
    self, Args, AstNode, DeclKeyword, Sigil, SubDef, SubName, VarDecl, Variable,
};
use camello_syntax::lang::{NodeExt, NodeKind, SyntaxNode, SyntaxToken, TokenExt, TokenKind};
use rowan::{TextRange, TextSize};

use crate::diag::{Code, Diagnostic, LineIndex};
use crate::interp;
use crate::pragma::{self, Enables};

/// Names that are always in scope, whatever the file declares.
///
/// perl's own, not a convenience list: `$_` and `@_`, the two `sort` gives a
/// comparison block, and the globals every program has. A name here is never
/// reported, whatever its sigil — `%ENV`, `$ENV{PATH}` and `@ENV{...}` are one
/// variable read three ways.
const ALWAYS_IN_SCOPE: &[&str] = &[
    "_", "a", "b", "ARGV", "ARGVOUT", "ENV", "INC", "SIG", "STDIN", "STDOUT", "STDERR", "DATA",
    "AUTOLOAD", "ISA", "0",
];

/// The variables `use English` binds, read off `English.pm`'s own glob
/// assignments.
///
/// A module that exports a variable is running code camello does not run
/// (`docs/typecheck.md`, non-goals), so in general the export list is not
/// visible until the dependency resolver of milestone 4. The few the corpus
/// actually reaches for are a table (see [`exported_variables`]).
const ENGLISH_NAMES: &[&str] = &[
    "ACCUMULATOR",
    "ARG",
    "ARRAY_BASE",
    "BASETIME",
    "CHILD_ERROR",
    "COMPILING",
    "DEBUGGING",
    "EFFECTIVE_GROUP_ID",
    "EFFECTIVE_USER_ID",
    "EGID",
    "ERRNO",
    "EUID",
    "EVAL_ERROR",
    "EXCEPTIONS_BEING_CAUGHT",
    "EXECUTABLE_NAME",
    "EXTENDED_OS_ERROR",
    "FORMAT_FORMFEED",
    "FORMAT_LINE_BREAK_CHARACTERS",
    "FORMAT_LINES_LEFT",
    "FORMAT_LINES_PER_PAGE",
    "FORMAT_NAME",
    "FORMAT_PAGE_NUMBER",
    "FORMAT_TOP_NAME",
    "GID",
    "INPLACE_EDIT",
    "INPUT_LINE_NUMBER",
    "INPUT_RECORD_SEPARATOR",
    "LAST_MATCH_END",
    "LAST_MATCH_START",
    "LAST_PAREN_MATCH",
    "LAST_REGEXP_CODE_RESULT",
    "LAST_SUBMATCH_RESULT",
    "LIST_SEPARATOR",
    "MATCH",
    "NR",
    "OFMT",
    "OFS",
    "OLD_PERL_VERSION",
    "ORS",
    "OS_ERROR",
    "OSNAME",
    "OUTPUT_AUTOFLUSH",
    "OUTPUT_FIELD_SEPARATOR",
    "OUTPUT_RECORD_SEPARATOR",
    "PERL_VERSION",
    "PERLDB",
    "PID",
    "POSTMATCH",
    "PREMATCH",
    "PROCESS_ID",
    "PROGRAM_NAME",
    "REAL_GROUP_ID",
    "REAL_USER_ID",
    "RS",
    "SUBSCRIPT_SEPARATOR",
    "SUBSEP",
    "SYSTEM_FD_MAX",
    "UID",
    "WARNING",
];

/// Modules that export a variable rather than a sub, and what they export.
/// See [`ENGLISH_NAMES`] for why this is a table.
///
/// Reading `@EXPORT` would not find any of these, which is what earns them the
/// table rather than a wait for the resolver: `English` and `Config` assign to
/// globs from their own `import`, and `Regexp::Common` writes
/// `*{caller() . "::RE"} = \%RE` — unconditionally, before it has looked at
/// its import list, so `%RE` is there whatever the `use` line says.
fn exported_variables(module: &str) -> &'static [&'static str] {
    match module {
        "English" => ENGLISH_NAMES,
        "Config" => &["Config"],
        // Not `Regexp::Common::number` and its siblings: they are loaded
        // through this one, and a file that names a sub-module directly gets
        // the patterns registered without the `%RE` that reads them.
        "Regexp::Common" => &["RE"],
        _ => &[],
    }
}

/// How a name came to be bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    My,
    State,
    Our,
    /// `use vars qw($x)`.
    Vars,
    /// What a sub takes: a signature parameter, an `args` item, or a name in a
    /// `my (...) = @_` unpacking.
    Param,
    /// `catch ($e)` — bound by the construct whether the body wants it or not.
    Caught,
    /// The `class` feature's `field`: a per-instance slot every `method` of
    /// the class sees.
    Field,
    /// `$_`, `@_`, `%ENV` — bound by perl, not by the file.
    Implicit,
}

impl BindingKind {
    /// What never reading it is reported as, or `None` when it is not worth
    /// saying.
    ///
    /// `our` names a package variable that another file may be the reader of,
    /// and a `catch` variable is bound by the construct rather than by a
    /// choice to hold a value, so neither is unused in the sense meant here. A
    /// parameter is its own code: it is declared by the caller's shape, and it
    /// goes on saying what the sub takes whether or not the body reads it
    /// (`docs/types.md`, DIAG-12).
    const fn unused_code(self) -> Option<Code> {
        match self {
            BindingKind::My | BindingKind::State | BindingKind::Field => Some(Code::UnusedVariable),
            BindingKind::Param => Some(Code::UnusedParameter),
            _ => None,
        }
    }

    const fn reports_shadowing(self) -> bool {
        matches!(self, BindingKind::My | BindingKind::State)
    }
}

#[derive(Debug, Clone)]
struct Binding {
    sigil: Sigil,
    name: String,
    range: TextRange,
    kind: BindingKind,
    used: bool,
    /// A value held for its destructor (`docs/types.md`, DIAG-12d): bound on
    /// purpose, never read on purpose.
    guard: bool,
}

#[derive(Debug, Default)]
struct Scope {
    /// Indices into [`Pass::bindings`], newest last so a redeclaration in one
    /// scope resolves to the newer one.
    bindings: Vec<usize>,
    /// Sigil, then name, to the binding. Nested rather than keyed on the pair
    /// so that resolving a reference borrows its name instead of copying it.
    names: HashMap<Sigil, HashMap<String, usize>>,
}

impl Scope {
    fn lookup(&self, sigil: Sigil, name: &str) -> Option<usize> {
        self.names.get(&sigil)?.get(name).copied()
    }
}

/// One binding, as the walk resolved it (`docs/lsp.md`, "What sema must newly
/// expose").
///
/// The pass's own [`Binding`] carries the bookkeeping — whether it was read,
/// whether it is a guard — that only the pass has a use for. What leaves is
/// where the name was written and what wrote it, which is what hover, go-to
/// -definition and a later rename all ask for.
#[derive(Debug, Clone)]
pub struct BindingInfo {
    pub sigil: Sigil,
    pub name: String,
    pub range: TextRange,
    pub kind: BindingKind,
}

impl BindingInfo {
    /// `$x`, `@list` — the name as it is written.
    #[must_use]
    pub fn display(&self) -> String {
        written(self.sigil, &self.name)
    }
}

/// `$x`, `@list` — a name as it is written, sigil first.
fn written(sigil: Sigil, name: &str) -> String {
    format!("{}{name}", sigil.as_str())
}

/// One reference, and the binding it resolved to.
#[derive(Debug, Clone, Copy)]
pub struct Reference {
    pub range: TextRange,
    /// An index into [`ScopeReport::bindings`].
    pub binding: usize,
}

/// The result of walking one file's scopes.
///
/// The diagnostics are what `camello check` reads. The resolution table
/// beside them is what an editor reads: `scope.rs` resolved every reference
/// already, and until `docs/lsp.md` asked for it the answer died in a local
/// (`docs/lsp.md`, "The scope table").
pub struct ScopeReport {
    pub diagnostics: Vec<Diagnostic>,
    pub bindings: Vec<BindingInfo>,
    pub references: Vec<Reference>,
}

impl ScopeReport {
    /// The binding a reference at `offset` resolves to, and the reference's
    /// own range.
    ///
    /// The innermost match wins, which for a lexical reference is the only
    /// match: reference ranges do not nest.
    #[must_use]
    pub fn reference_at(&self, offset: TextSize) -> Option<(&Reference, &BindingInfo)> {
        self.references
            .iter()
            .filter(|reference| reference.range.contains_inclusive(offset))
            .min_by_key(|reference| reference.range.len())
            .and_then(|reference| {
                self.bindings
                    .get(reference.binding)
                    .map(|binding| (reference, binding))
            })
    }

    /// The binding *declared* at `offset`, for a hover over the `my` itself.
    #[must_use]
    pub fn binding_at(&self, offset: TextSize) -> Option<&BindingInfo> {
        self.bindings
            .iter()
            .filter(|binding| !binding.range.is_empty() && binding.range.contains_inclusive(offset))
            .min_by_key(|binding| binding.range.len())
    }
}

/// Walk a file and report what its scopes say.
///
/// `guards` names the classes a project holds values of for their destructors,
/// beyond the ones [`GUARD_NAMES`] knows.
#[must_use]
pub fn analyse(
    root: &SyntaxNode,
    source: &str,
    guards: &[String],
    enables: &dyn Fn(&str) -> Enables,
    exported: &dyn Fn(&str, bool) -> Option<Vec<String>>,
    package_vars: &dyn Fn(&str) -> Vec<String>,
) -> ScopeReport {
    let mut pass = Pass::new(
        source,
        guards,
        StrictRegions::of(root, enables),
        exported,
        package_vars,
    );
    pass.run(root);
    let bindings = pass
        .bindings
        .iter()
        .map(|binding| BindingInfo {
            sigil: binding.sigil,
            name: binding.name.clone(),
            range: binding.range,
            kind: binding.kind,
        })
        .collect();
    ScopeReport {
        diagnostics: pass.diagnostics,
        bindings,
        references: pass.references,
    }
}

/// Where in the file an undeclared name becomes an error.
///
/// Two departures from the design document, both of them the quiet reading and
/// both of them what perl does:
///
/// - `strict` is *read*, not assumed. A file that never asks for it is a file
///   where an undeclared name is a package variable and a legal program, so
///   there is nothing to report.
/// - it is *positional*. `use strict` is a lexical pragma, and code above it
///   is not under it: `WWW::RobotRules` sets `$VERSION` on line 3 and says
///   `use strict` on line 6, which is legal.
///
/// `use strict` inside a block ends with the block. `no strict` (bare, or
/// naming `vars`) turns it off again from where it appears. Taking that to
/// the end of the file rather than to the end of its block is the quiet
/// reading, and the one a file that says it once means.
#[derive(Debug, Default)]
pub struct StrictRegions {
    /// `(offset, on)`, sorted, so a use finds the last event above it.
    events: Vec<(TextSize, bool)>,
}

impl StrictRegions {
    #[must_use]
    ///
    /// `enables` says what a `use` of a module turns on (`docs/lint.md`,
    /// LINT-5g); a module it cannot answer for turns nothing on here, which
    /// is the quiet reading for a pass that reports where `strict` is on.
    pub fn of(root: &SyntaxNode, enables: &dyn Fn(&str) -> Enables) -> Self {
        let mut events = Vec::new();
        let mut on = false;
        Self::walk(root, enables, &mut on, &mut events);
        events.sort_by_key(|(offset, _)| *offset);
        StrictRegions { events }
    }

    /// `use strict` ends with the block it is in, as perl's lexical pragmas
    /// do; `no strict` is taken to the end of the file, the quiet reading.
    fn walk(
        node: &SyntaxNode,
        enables: &dyn Fn(&str) -> Enables,
        on: &mut bool,
        events: &mut Vec<(TextSize, bool)>,
    ) {
        match node.node_kind() {
            NodeKind::USE_STMT => {
                let statement = ast::UseStmt::cast(node.clone()).expect("kind checked");
                let turns_on = match statement.module() {
                    Some(_) if pragma::imports_nothing(&statement) => false,
                    Some(module) => match enables(&module) {
                        Enables::Known(pragmas) => pragmas.strict,
                        Enables::Unknown => false,
                    },
                    None => pragma::by_version(node).strict,
                };
                if turns_on {
                    events.push((node.text_range().end(), true));
                    *on = true;
                }
                return;
            }
            NodeKind::NO_STMT => {
                let statement = ast::NoStmt::cast(node.clone()).expect("kind checked");
                if statement.module().as_deref() == Some("strict") && disables_vars(&statement) {
                    events.push((node.text_range().start(), false));
                    *on = false;
                }
                return;
            }
            _ => {}
        }
        let before = *on;
        for child in node.children() {
            Self::walk(&child, enables, on, events);
        }
        if node.node_kind() == NodeKind::BLOCK && *on && !before {
            events.push((node.text_range().end(), false));
            *on = false;
        }
    }

    #[must_use]
    pub fn at(&self, offset: TextSize) -> bool {
        self.events
            .iter()
            .take_while(|(at, _)| *at <= offset)
            .last()
            .is_some_and(|(_, on)| *on)
    }

    #[must_use]
    pub fn anywhere(&self) -> bool {
        self.events.iter().any(|(_, on)| *on)
    }
}

/// Whether a `no strict ...` turns off the part this pass depends on.
fn disables_vars(statement: &ast::NoStmt) -> bool {
    let Some(arguments) = statement.arguments() else {
        return true;
    };
    let text = arguments.text().to_string();
    text.contains("vars") || text.trim().is_empty()
}

struct Pass<'a> {
    source: &'a str,
    /// The variables `use` of a module brings in, as
    /// [`crate::Program::exported_variables`] reads them.
    exported: &'a dyn Fn(&str, bool) -> Option<Vec<String>>,
    /// A `use` brought variables nobody can name — a computed `use vars`, a
    /// `:tag` of a module that computes its lists. From there on an
    /// undeclared name may be one of them, and nothing is reported.
    unnamed_imports: bool,
    /// What `use vars` declared for a package, in this file or another
    /// (`docs/types.md`, DIAG-1e).
    package_vars: &'a dyn Fn(&str) -> Vec<String>,
    /// Guard classes beyond [`GUARD_NAMES`], from `camello.toml`.
    guards: &'a [String],
    bindings: Vec<Binding>,
    scopes: Vec<Scope>,
    /// Every reference that resolved, and to which binding — the resolution
    /// the pass performs anyway, kept instead of discarded
    /// (`docs/lsp.md`, "The scope table").
    references: Vec<Reference>,
    diagnostics: Vec<Diagnostic>,
    strict: StrictRegions,
    /// Whether the heredoc body starting here interpolates, keyed by the body
    /// token's start. Built once: the marker that says so is on another line.
    heredocs: HashMap<TextSize, bool>,
    /// Where the lines start, built the first time a diagnostic names one.
    lines: Option<LineIndex>,
}

impl<'a> Pass<'a> {
    fn new(
        source: &'a str,
        guards: &'a [String],
        strict: StrictRegions,
        exported: &'a dyn Fn(&str, bool) -> Option<Vec<String>>,
        package_vars: &'a dyn Fn(&str) -> Vec<String>,
    ) -> Self {
        Pass {
            source,
            exported,
            unnamed_imports: false,
            package_vars,
            guards,
            bindings: Vec::new(),
            scopes: Vec::new(),
            references: Vec::new(),
            diagnostics: Vec::new(),
            strict,
            heredocs: HashMap::new(),
            lines: None,
        }
    }

    fn run(&mut self, root: &SyntaxNode) {
        self.heredocs = interp::heredoc_interpolation(root);
        self.push_scope();
        for name in ALWAYS_IN_SCOPE {
            for sigil in [
                Sigil::Scalar,
                Sigil::Array,
                Sigil::Hash,
                Sigil::Code,
                Sigil::Typeglob,
            ] {
                self.declare_raw(
                    sigil,
                    (*name).to_string(),
                    TextRange::default(),
                    BindingKind::Implicit,
                );
            }
        }
        self.walk_children(root);
        self.pop_scope();
        self.diagnostics.sort_by_key(|d| (d.range.start(), d.code));
    }

    // ----- scopes -----

    fn push_scope(&mut self) {
        self.scopes.push(Scope::default());
    }

    fn pop_scope(&mut self) {
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        for index in scope.bindings {
            let binding = &self.bindings[index];
            if binding.used || binding.guard || !reports_unused_name(&binding.name) {
                continue;
            }
            let Some(code) = binding.kind.unused_code() else {
                continue;
            };
            let display = written(binding.sigil, &binding.name);
            let message = if code == Code::UnusedParameter {
                format!("`{display}` is taken as a parameter and never read")
            } else {
                format!("`{display}` is declared and never read")
            };
            self.diagnostics
                .push(Diagnostic::new(code, binding.range, message));
        }
    }

    fn declare_raw(
        &mut self,
        sigil: Sigil,
        name: String,
        range: TextRange,
        kind: BindingKind,
    ) -> usize {
        let scope = self
            .scopes
            .len()
            .checked_sub(1)
            .expect("a scope is always open");
        self.declare_in(scope, sigil, name, range, kind)
    }

    /// Bind a name in the scope at `scope`, counted from the file's.
    fn declare_in(
        &mut self,
        scope: usize,
        sigil: Sigil,
        name: String,
        range: TextRange,
        kind: BindingKind,
    ) -> usize {
        let index = self.bindings.len();
        self.bindings.push(Binding {
            sigil,
            name: name.clone(),
            range,
            kind,
            used: false,
            guard: false,
        });
        let scope = &mut self.scopes[scope];
        scope.bindings.push(index);
        scope.names.entry(sigil).or_default().insert(name, index);
        index
    }

    fn declare(&mut self, variable: &Variable, kind: BindingKind) -> Option<usize> {
        let name = variable.name()?;
        if kind.reports_shadowing() && reports_unused_name(&name) {
            if let Some(outer) = self.lookup_outer(variable.sigil(), &name) {
                let display = variable.display();
                let outer_line = self.line_of(self.bindings[outer].range.start());
                self.diagnostics.push(Diagnostic::new(
                    Code::ShadowedVariable,
                    variable.range(),
                    format!("`{display}` shadows the one declared on line {outer_line}"),
                ));
            }
        }
        Some(self.declare_raw(variable.sigil(), name, variable.range(), kind))
    }

    /// The binding this name would have resolved to before the declaration,
    /// looking past the innermost scope only when the innermost does not bind
    /// it — a second `my $x` in one block is a redeclaration, not shadowing.
    fn lookup_outer(&self, sigil: Sigil, name: &str) -> Option<usize> {
        for scope in self.scopes.iter().rev() {
            if let Some(index) = scope.lookup(sigil, name) {
                return (self.bindings[index].kind != BindingKind::Implicit).then_some(index);
            }
        }
        None
    }

    /// The binding a name resolves to here, marked as read on the way past.
    ///
    /// It answers with *which* binding rather than with whether there was
    /// one, because that is the answer an editor wants and the pass had it
    /// already (`docs/lsp.md`, "The scope table").
    fn resolve(&mut self, sigil: Sigil, name: &str) -> Option<usize> {
        for scope in self.scopes.iter().rev() {
            if let Some(index) = scope.lookup(sigil, name) {
                self.bindings[index].used = true;
                return Some(index);
            }
        }
        None
    }

    /// Record where a reference was written and what it reached.
    ///
    /// A zero-width range is one of the implicit bindings perl makes, which
    /// nothing in the file declared and nothing can be sent to.
    fn record_reference(&mut self, binding: Option<usize>, range: TextRange) {
        if let Some(binding) = binding {
            self.references.push(Reference { binding, range });
        }
    }

    fn line_of(&mut self, offset: TextSize) -> usize {
        let source = self.source;
        self.lines
            .get_or_insert_with(|| LineIndex::new(source))
            .position(source, usize::from(offset))
            .line
    }

    // ----- uses -----

    fn use_name(&mut self, sigil: Sigil, name: &str, range: TextRange) {
        // A sub, a glob, and a package-qualified name are all things `my` never
        // declared, so none of them is this diagnostic's business.
        if matches!(sigil, Sigil::Code | Sigil::Typeglob)
            || name.contains("::")
            || name.chars().all(|ch| ch.is_ascii_digit())
            || name.starts_with('^')
            || ALWAYS_IN_SCOPE.contains(&name)
        {
            let found = self.resolve(sigil, name);
            self.record_reference(found, range);
            return;
        }
        let found = self.resolve(sigil, name);
        self.record_reference(found, range);
        if found.is_some() || self.unnamed_imports || !self.strict.at(range.start()) {
            return;
        }
        let display = written(sigil, name);
        self.diagnostics.push(Diagnostic::new(
            Code::UndeclaredVariable,
            range,
            format!("`{display}` is not declared in this scope"),
        ));
    }

    fn use_variable(&mut self, variable: &Variable, sigil: Sigil) {
        let Some(name) = variable.name() else {
            return;
        };
        self.use_name(sigil, &name, variable.range());
    }

    // ----- the walk -----

    fn walk_children(&mut self, node: &SyntaxNode) {
        for element in node.children_with_tokens() {
            match element {
                rowan::NodeOrToken::Node(child) => self.walk(&child),
                rowan::NodeOrToken::Token(token) => self.scan_token(&token),
            }
        }
    }

    fn walk_scoped(&mut self, node: &SyntaxNode) {
        self.push_scope();
        self.walk_children(node);
        self.pop_scope();
    }

    fn walk(&mut self, node: &SyntaxNode) {
        match node.node_kind() {
            NodeKind::BLOCK
            | NodeKind::IF_STMT
            | NodeKind::LOOP_STMT
            | NodeKind::TRY_STMT
            | NodeKind::GIVEN_STMT
            | NodeKind::CATCH_CLAUSE
            | NodeKind::WHEN_CLAUSE
            | NodeKind::DO_BLOCK_EXPR => self.walk_scoped(node),
            NodeKind::PHASE_BLOCK => self.walk_phase_block(node),

            NodeKind::SUB_DEF => self.walk_sub(node),
            NodeKind::ANON_SUB_EXPR => self.walk_anon_sub(node),

            NodeKind::VAR_DECL => self.walk_var_decl(node),
            NodeKind::CATCH_PARAM => {
                for variable in node.children().filter_map(Variable::cast) {
                    self.declare(&variable, BindingKind::Caught);
                }
            }
            NodeKind::SIGNATURE_PARAM => {
                // The default is evaluated in the caller's scope conceptually,
                // but it may refer to an earlier parameter; either way it is
                // read before this one is bound.
                for child in node.children() {
                    if child.node_kind() == NodeKind::SIGNATURE_DEFAULT {
                        self.walk(&child);
                    }
                }
                if let Some(variable) =
                    ast::SignatureParam::cast(node.clone()).and_then(|param| param.variable())
                {
                    self.declare(&variable, BindingKind::Param);
                }
            }

            // `my $x = $x` reads the outer `$x`: a declaration takes effect at
            // the end of the statement it is in, so the value comes first.
            // `our` is the exception: it names the package variable from where
            // it is written, so `our %h = (..., %h)` reads the one it declares.
            NodeKind::ASSIGN_EXPR => {
                let children: Vec<_> = node.children().collect();
                let our_first = children.first().is_some_and(|first| {
                    first.node_kind() == NodeKind::VAR_DECL
                        && VarDecl::cast(first.clone())
                            .and_then(|declaration| declaration.keyword())
                            == Some(DeclKeyword::Our)
                });
                if our_first {
                    self.walk(&children[0]);
                }
                for child in children.iter().skip(1) {
                    self.walk(child);
                }
                if let (false, Some(first)) = (our_first, children.first()) {
                    self.walk(first);
                }
                for token in ast::tokens(node) {
                    self.scan_token(&token);
                }
            }

            NodeKind::HASH_SUBSCRIPT_EXPR => self.walk_subscript(node, Sigil::Hash),
            NodeKind::ARRAY_SUBSCRIPT_EXPR => self.walk_subscript(node, Sigil::Array),

            NodeKind::BLOCK_DEREF_EXPR => self.walk_block_deref(node),

            NodeKind::SCALAR_VAR
            | NodeKind::ARRAY_VAR
            | NodeKind::HASH_VAR
            | NodeKind::CODE_VAR
            | NodeKind::TYPEGLOB_VAR
            | NodeKind::ARRAY_LAST_INDEX => {
                let variable = Variable::cast(node.clone()).expect("kind checked");
                let sigil = variable.sigil();
                self.use_variable(&variable, sigil);
                self.walk_children(node);
            }

            NodeKind::USE_STMT => self.walk_use(node),
            NodeKind::PACKAGE_STMT => {
                let name = ast::PackageStmt::cast(node.clone()).and_then(|package| package.name());
                if let Some(name) = name {
                    // Declared in another file, so nothing here to point at
                    // and nothing a `my` here shadows: implicit, as perl's
                    // own names are.
                    for variable in (self.package_vars)(&name) {
                        let (sigil, bare) = split_sigil(&variable);
                        if let Some(sigil) = sigil {
                            self.declare_in(
                                0,
                                sigil,
                                bare,
                                TextRange::default(),
                                BindingKind::Implicit,
                            );
                        }
                    }
                }
                self.walk_children(node);
            }

            // A name is not a variable, and its tokens hold nothing to scan.
            NodeKind::SUB_NAME | NodeKind::LABEL | NodeKind::ATTR => {}

            _ => self.walk_children(node),
        }
    }

    /// `$h{k}` is an element of `%h`; only an arrow keeps the scalar.
    fn walk_subscript(&mut self, node: &SyntaxNode, container: Sigil) {
        let arrow = ast::tokens(node).any(|token| token.token_kind() == TokenKind::ARROW);
        let mut children = node.children();
        if let Some(base) = children.next() {
            match Variable::cast(base.clone()) {
                Some(variable) if !arrow => {
                    let sigil = match variable.sigil() {
                        // `&h{...}` and `*h{...}` are neither of these.
                        Sigil::Code | Sigil::Typeglob => variable.sigil(),
                        _ => container,
                    };
                    self.use_variable(&variable, sigil);
                    self.walk_children(&base);
                }
                _ => self.walk(&base),
            }
        }
        for child in children {
            self.walk(&child);
        }
        for token in ast::tokens(node) {
            self.scan_token(&token);
        }
    }

    /// `${name}` is `$name`; `${ EXPR }` is a dereference of what `EXPR` says.
    fn walk_block_deref(&mut self, node: &SyntaxNode) {
        let sigil = ast::tokens(node).find_map(|token| match token.token_kind() {
            TokenKind::SCALAR_SIGIL => Some(Sigil::Scalar),
            TokenKind::ARRAY_SIGIL => Some(Sigil::Array),
            TokenKind::HASH_SIGIL => Some(Sigil::Hash),
            TokenKind::CODE_SIGIL => Some(Sigil::Code),
            TokenKind::TYPEGLOB_SIGIL => Some(Sigil::Typeglob),
            _ => None,
        });
        let mut children = node.children();
        let inner = children.next();
        match (sigil, inner) {
            (Some(sigil), Some(inner)) if inner.node_kind() == NodeKind::SUB_NAME => {
                let name = SubName::cast(inner).expect("kind checked").text();
                self.use_name(sigil, &name, node.text_range());
            }
            (_, Some(inner)) => self.walk(&inner),
            (_, None) => {}
        }
        for child in children {
            self.walk(&child);
        }
    }

    fn walk_var_decl(&mut self, node: &SyntaxNode) {
        let declaration = VarDecl::cast(node.clone()).expect("kind checked");
        // `local our ($x)` declares as `our` does, and localises besides.
        let keyword = if ast::tokens(node).any(|token| token.token_kind() == TokenKind::OUR_KW) {
            Some(DeclKeyword::Our)
        } else {
            declaration.keyword()
        };
        let kind = match keyword {
            Some(DeclKeyword::My) => BindingKind::My,
            Some(DeclKeyword::State) => BindingKind::State,
            Some(DeclKeyword::Our) => BindingKind::Our,
            Some(DeclKeyword::Field) => BindingKind::Field,
            // `local` does not declare (`docs/typecheck.md`, "Scopes"). It
            // does not use, either: `local $x` names a package variable, and
            // whether that variable is one `strict` would have complained
            // about is a question about the `our` somewhere else, not here.
            Some(DeclKeyword::Local) | None => {
                for child in node.children() {
                    if child.node_kind() != NodeKind::DECL_TARGET {
                        self.walk(&child);
                    } else {
                        // Still read the keys: `local $SIG{$name}` uses `$name`.
                        for inner in child.descendants() {
                            if inner.node_kind() == NodeKind::SUBSCRIPT {
                                self.walk_children(&inner);
                            }
                        }
                    }
                }
                return;
            }
        };
        // A `my` that unpacks `@_`, or that stands inside an `args` list, is
        // a parameter however it is written: it says what the sub takes, and
        // a body that does not read it is a different thing to be told about
        // than a value nobody wanted.
        let kind = if kind == BindingKind::My && declares_parameters(node) {
            BindingKind::Param
        } else {
            kind
        };
        // An attribute on a `field` hands the name to something outside the
        // class body — `:param` to the constructor, `:reader` to a generated
        // accessor — so a body that never reads it is not the mistake
        // `unused-variable` is about (`docs/types.md`, DIAG-2a).
        let unread_by_design = (kind == BindingKind::Field && has_attribute(node))
            || (kind != BindingKind::Param && holds_a_guard(node, self.guards));
        for variable in declaration.targets() {
            if let Some(index) = self.declare(&variable, kind) {
                self.bindings[index].guard = unread_by_design;
            }
        }
    }

    fn walk_sub(&mut self, node: &SyntaxNode) {
        let definition = SubDef::cast(node.clone()).expect("kind checked");
        let invocant = definition.is_method();
        self.walk_sub_parts(definition.signature(), definition.body(), invocant);
    }

    fn walk_anon_sub(&mut self, node: &SyntaxNode) {
        let definition = ast::AnonSubExpr::cast(node.clone()).expect("kind checked");
        self.walk_sub_parts(definition.signature(), definition.body(), false);
    }

    /// `BEGIN { ... }` is a block like any other; `ADJUST { ... }` is run on
    /// an instance, and perl binds `$self` in it as it does in a `method`.
    fn walk_phase_block(&mut self, node: &SyntaxNode) {
        self.push_scope();
        let adjust = node
            .first_token()
            .is_some_and(|token| token.text() == "ADJUST");
        if adjust {
            self.declare_self();
        }
        self.walk_children(node);
        self.pop_scope();
    }

    /// `$self` in a `method` and an `ADJUST` block: the `class` feature binds
    /// it without the code naming it.
    fn declare_self(&mut self) {
        self.declare_raw(
            Sigil::Scalar,
            "self".to_string(),
            TextRange::default(),
            BindingKind::Implicit,
        );
    }

    /// A sub, named or not: one scope for its signature and body together.
    /// A `method` has an invocant, `$self`, as well.
    fn walk_sub_parts(
        &mut self,
        signature: Option<ast::SubSignature>,
        body: Option<ast::Block>,
        invocant: bool,
    ) {
        self.push_scope();
        if invocant {
            self.declare_self();
        }
        // `@_` and `$_` are bound inside every sub whatever its shape.
        self.declare_raw(
            Sigil::Array,
            "_".to_string(),
            TextRange::default(),
            BindingKind::Implicit,
        );
        if let Some(signature) = signature {
            self.walk(signature.syntax());
        }
        if let Some(body) = body {
            // The body's own BLOCK scope would hide the parameters from an
            // `unused` report that belongs to the sub, so the block is walked
            // without a second scope.
            self.walk_children(body.syntax());
        }
        self.pop_scope();
    }

    /// `use vars qw($x @y)` and an import list naming variables both declare;
    /// every other `use` is walked for the uses its arguments hold.
    fn walk_use(&mut self, node: &SyntaxNode) {
        let statement = ast::UseStmt::cast(node.clone()).expect("kind checked");
        let Some(module) = statement.module() else {
            return;
        };

        // `use English` binds a long name to each punctuation variable.
        for name in exported_variables(&module) {
            for sigil in [Sigil::Scalar, Sigil::Array, Sigil::Hash] {
                self.declare_file_scope(
                    sigil,
                    (*name).to_string(),
                    node.text_range(),
                    BindingKind::Vars,
                );
            }
        }

        // What the module exports: by default where there is no list, and
        // everything it offers where a `:tag` names a set this cannot expand.
        let listed = statement
            .arguments()
            .map(|arguments| declared_names(&arguments));
        let tagged = listed.as_ref().is_some_and(|names| {
            names
                .iter()
                .any(|name| name.starts_with([':', '-', '/', '!']))
        });
        if listed.is_none() || tagged {
            let Some(names) = (self.exported)(&module, tagged) else {
                self.unnamed_imports = true;
                return self.walk_children(node);
            };
            for name in names {
                let (sigil, bare) = split_sigil(&name);
                if let Some(sigil) = sigil {
                    self.declare_file_scope(sigil, bare, node.text_range(), BindingKind::Vars);
                }
            }
        }

        if let Some(arguments) = statement.arguments() {
            // `use vars map {@$_} values %vars` declares what it computes,
            // and reads what it computes it from.
            if module == "vars"
                && Args::elements(&arguments)
                    .iter()
                    .any(|element| crate::decl::listed_words(element).is_none())
            {
                self.unnamed_imports = true;
                return self.walk_children(node);
            }
            // A name with a sigil in an import list is a variable this file
            // now has: `use POSIX qw($errno)`, and `use vars` itself, which
            // the pragma's own documentation calls package-wide rather than
            // lexical — `Time::Zone` declares `%zoneOff` inside a block and
            // reads it in a sub two hundred lines later.
            for name in declared_names(&arguments) {
                let (sigil, bare) = split_sigil(&name);
                if let Some(sigil) = sigil {
                    self.declare_file_scope(sigil, bare, node.text_range(), BindingKind::Vars);
                }
            }
        }
        if module != "vars" {
            self.walk_children(node);
        }
    }

    /// Declare at the outermost scope, which is what a package-wide
    /// declaration means to a file.
    fn declare_file_scope(
        &mut self,
        sigil: Sigil,
        name: String,
        range: TextRange,
        kind: BindingKind,
    ) {
        self.declare_in(0, sigil, name, range, kind);
    }

    // ----- quoted constructs -----

    fn scan_token(&mut self, token: &SyntaxToken) {
        // The replacement of an `s///e` is Perl code, not a string: the
        // `my $indent` in it is a declaration this pass never saw, so
        // scanning it reported the use two lines later as undeclared.
        if token.token_kind() == TokenKind::INTERPOLATED_STRING && evaluated_replacement(token) {
            return;
        }
        let start = usize::from(token.text_range().start());
        let pattern = token.token_kind() == TokenKind::REGEX_PATTERN;
        for found in interp::uses_in(token, &self.heredocs) {
            let range = TextRange::new(
                TextSize::from((start + found.offset) as u32),
                TextSize::from((start + found.offset + found.len) as u32),
            );
            // In a pattern perl guesses whether `$x[...]` is an element of
            // `@x` or `$x` before a character class, and `$x{2,}` an element
            // of `%x` or `$x` before a quantifier. Where only the scalar is
            // declared, the scalar is what working code means.
            if pattern && found.element && self.lookup_outer(found.sigil, &found.name).is_none() {
                if let Some(binding) = self.resolve(Sigil::Scalar, &found.name) {
                    self.record_reference(Some(binding), range);
                    continue;
                }
            }
            self.use_name(found.sigil, &found.name, range);
        }
    }
}

/// Classes and functions that hand back a value held for its destructor.
///
/// `my $guard = Scope::Guard->new(sub { ... })` binds a name it will never
/// read: the value's whole job is to go out of scope. Recognition is by what
/// produced it rather than by what the name is, so a project that calls it
/// `$_g` gets the same answer as one that calls it `$guard`; a project with a
/// guard class of its own names it in `camello.toml`.
/// This list is the *syntactic* half. The other half is the class: a value
/// whose type is an instance of a class declaring `DESTROY` is held for that
/// destructor whatever produced it, and the body pass decides that one
/// (`Program::has_destructor`). A name is still needed where the type does not
/// arrive — `start_scope_container` is exported from another file, and a
/// bareword call to an imported sub is not typed yet.
pub const GUARD_NAMES: &[&str] = &[
    "Scope::Guard",
    "Guard",
    "guard",
    "scope_guard",
    "SCOPE_GUARD",
    "Scope::Container",
    "start_scope_container",
];

/// The value a `my` was given, or `None` when it was given none.
fn initialiser(node: &SyntaxNode) -> Option<SyntaxNode> {
    let assign = ast::Assign::cast(node.parent()?)?;
    let target = assign.target()?;
    if target.text_range() != node.text_range() {
        return None;
    }
    assign.value()
}

/// Whether this `my` is the sub's parameter list rather than a local.
///
/// The two shapes `docs/types.md` calls unpacking (ANNOT-6) — `my (...) = @_` and `my $x
/// = shift`, with or without a default — and Smart::Args' `args my $x => T`, which is a `my` written
/// inside a call.
fn declares_parameters(node: &SyntaxNode) -> bool {
    for ancestor in node.ancestors().skip(1) {
        match ancestor.node_kind() {
            NodeKind::EXPR_STMT | NodeKind::VAR_DECL_STMT | NodeKind::BLOCK => break,
            _ => {}
        }
        let named_args = ast::Call::cast(ancestor)
            .and_then(|call| call.callee_name())
            .is_some_and(|name| name == "args" || name == "args_pos");
        if named_args {
            return true;
        }
    }
    let Some(value) = initialiser(node) else {
        return false;
    };
    crate::decl::is_argument_list(&value) || crate::decl::shift_of_args(value).is_some()
}

/// Whether a declaration carries an attribute — `field $x :param`.
fn has_attribute(node: &SyntaxNode) -> bool {
    node.children()
        .any(|child| child.node_kind() == NodeKind::ATTR)
}

/// Whether this `my` holds a value for its destructor ([`GUARD_NAMES`]).
fn holds_a_guard(node: &SyntaxNode, extra: &[String]) -> bool {
    let Some(value) = initialiser(node) else {
        return false;
    };
    let is_guard =
        |name: &str| GUARD_NAMES.contains(&name) || extra.iter().any(|guard| guard == name);
    if value.node_kind() == NodeKind::METHOD_CALL_EXPR {
        // `Scope::Guard->new(...)`, and any other constructor on the class.
        return ast::MethodCallExpr::cast(value)
            .and_then(|call| call.invocant())
            .and_then(ast::Call::cast)
            .and_then(|invocant| invocant.callee_name())
            .is_some_and(|name| is_guard(&name));
    }
    let Some(name) = ast::Call::cast(value).and_then(|call| call.callee_name()) else {
        return false;
    };
    // `guard { ... }`, `Guard::guard { ... }`, `Scope::Guard::guard(...)`.
    is_guard(&name)
        || name
            .rsplit_once("::")
            .is_some_and(|(package, _)| is_guard(package))
}

/// Whether never reading this name is worth a word.
///
/// A leading underscore is the language-wide way of saying "bound on purpose,
/// not read", and `$self` / `$class` are unpacked because the shape of `@_`
/// says to, not because the body was going to use them.
fn reports_unused_name(name: &str) -> bool {
    !name.starts_with('_') && name != "self" && name != "class"
}

/// `$x` → `(Some(Scalar), "x")`.
fn split_sigil(text: &str) -> (Option<Sigil>, String) {
    let mut chars = text.chars();
    let sigil = match chars.next() {
        Some('$') => Some(Sigil::Scalar),
        Some('@') => Some(Sigil::Array),
        Some('%') => Some(Sigil::Hash),
        Some('&') => Some(Sigil::Code),
        Some('*') => Some(Sigil::Typeglob),
        _ => None,
    };
    (sigil, chars.as_str().to_string())
}

/// The names in a `use vars` argument list, however it is written.
fn declared_names(arguments: &SyntaxNode) -> Vec<String> {
    Args::elements(arguments)
        .iter()
        .filter_map(crate::decl::listed_words)
        .flatten()
        .collect()
}

/// Whether this is the replacement half of an `s///e`.
fn evaluated_replacement(token: &SyntaxToken) -> bool {
    let Some(parent) = token.parent() else {
        return false;
    };
    if parent.node_kind() != NodeKind::S_EXPR {
        return false;
    }
    interp::has_flag(token, 'e')
}
