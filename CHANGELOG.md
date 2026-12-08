# Changelog

## Unreleased

### Added

- `camello check` reports thirteen lint rules, each a `warning`: ways of writing
  Perl that do not do what they say (`docs/lint.md`, LINT-1..LINT-12).
- `## no critic`, with or without Perl::Critic policy names, silences the lint
  rules (LINT-OFF).
- `[check] strict-equivalent-modules` names modules whose `use` turns on
  `strict` and `warnings` (LINT-5h).
- A file `.gitattributes` marks `linguist-generated` is reported on by nothing
  (OFF-3).

### Changed

- `camello check` and `camello lsp` report what rests on types — `arity`,
  `type-mismatch`, `unknown-method`, `maybe-deref` and the rest — only under
  `--types` or `[check] types = true` (DIAG-0).
- Without `--types`, `camello check` skips cross-file return inference and
  runs in about half the time (DIAG-0).
- `use 5.012`, `use Test2::V0`, `use Role::Tiny` and the like, and a project
  module whose `sub import` imports `strict`, turn `strict` on for
  `undeclared-variable` too (LINT-5g).
- A flag value camello does not know — `--error-on`, `--min-severity`,
  `--format`, `--disable`, `--encoding`, `--only` — is a usage error: clap
  says so with the values it takes, and the exit status is 2, as for an
  unknown flag. It was 1. The comma-separated flags may also be repeated:
  `--disable arity --disable unused-variable`.
- Internal cleanup: diagnostic codes and the reasons `dev check` leaves a
  question unanswered are typed rather than kept as strings, with no change to
  formatting or diagnostics (#395).
- Internal cleanup: the parser and the checker copy, clone and rescan less,
  with no change to formatting or diagnostics (#398).
- Internal cleanup: dead code in the parser, the checker and the language
  server is removed, with no change to formatting or diagnostics (#396).
- Internal cleanup: duplicated code in the lexer, the formatter and the
  language server is folded together, with no change to formatting or
  diagnostics (#394).

### Fixed

- `undeclared-variable` no longer reports variables that are declared where
  it did not look: an import, `local our`, a string, `use vars` (DIAG-1a..e).
- `__END__` and `__DATA__` followed by a character other than a letter, digit
  or `_`, as in `__DATA__;`, start the data section as perl reads them (#416).
- `print $n / 2` and `say $x // "d"` divide and default instead of taking
  `$n` as a filehandle and `/` as the start of a match (#417).
- `ADJUST { ... }` in a `class` parses as a phase block (#419).
- A form feed between a quote-like keyword and its delimiter, as in `q\f(abc)`,
  is whitespace, as it is everywhere else, instead of the delimiter.
- `$self` in a `method` and an `ADJUST` block is declared, and no longer
  reported as `undeclared-variable` (#420).
- `camello check` prints a parse error with its line and column, and the JSON
  form carries its range instead of `1:1` (#418).
- `camello check` exits 1 when a file does not parse, whatever `--error-on`
  says; it exited 0 when that was all it found.
- `$x->foo if $x`, `$x ? $x->foo : undef` and `while ($x) { $x->foo }` are
  narrowed like an `if`, and no longer report `maybe-deref` (NARROW-8).
- `if (!$x) { return }` narrows `$x` below it, and a call to a sub that ends
  in `die`, function or method, is a guard like `die` itself (NARROW-5,
  NARROW-5a).
- An element read through a variable or another element, `$x->{a}` with `$x`
  possibly undef, autovivifies and no longer reports `maybe-deref`; one
  through a call's value still does (INFER-5b, #413).
- A condition on an element reached by constant subscripts, `if ($h->{x})` or
  `return unless $self->{row}`, narrows that element (NARROW-9, #410).
- `if (@$a)`, `while (@$a)` and `return unless @$a` narrow `$a->[0]` and
  `$a->[-1]`, and a negative index such as `$a->[-1]` is a path (NARROW-9f,
  NARROW-9a, NARROW-9g, #410).
- `my ($t, $err) = f()` over `(Thing, Undef) | (Undef, Err)` keeps the two
  tied, so `return if $err` leaves `$t` a `Thing` (NARROW-10, #412).
- An `if` or a guard inside `do { ... }` or `eval { ... }` narrows as it does
  outside one (NARROW-8d).
- The VS Code extension bundles `brace-expansion` 2.1.7, past three
  denial-of-service advisories.

## 0.2.5 — 2026-11-05

`camello format` output changes: a file formatted by 0.2.4 may not pass
`--check` where it holds a `qw(...)` (Changed), a bracket closed on a line of
its own after a call without parentheses, or a blank line after a comment
ending in `{` (Fixed).

### Changed

- `camello format --stop-on-first-error` is deprecated and does nothing: a
  source that does not parse exits 1 and is left alone with or without it
  (#403).
- An error that stops a run is printed through miette's report handler, as a
  parse error already is (#402).
- Internal cleanup: the command line exits only from `main`, and reads and
  writes sources through one module (#402).
- A multi-line `qw(...)` is indented like a bracket, and the spacing inside a
  one-line one is normalised (INDENT-2, SPACING-7, #386).
- `camello check` stops on a value in `camello.toml` it cannot read even where
  a flag overrides it, as it does on a file that does not parse (#384).
- `camello format` over a tree writes its summary, and the files it left alone,
  to standard error; standard output carries only the paths `--check` and
  `--list-different` name.
- `[check] lib` in `camello.toml` joins the roots `camello check` resolves
  `use Foo` in, as it already did for `camello lsp`, so `camello check t`
  finds `lib/Foo.pm`.

### Fixed

- `0x1E` and other hex, binary and octal literals are `Int`, not `Num` (#401).
- A `return` or `die` inside an anonymous sub or `eval` no longer makes the
  statement holding it a guard; `COND or do { ...; return }` still is
  (NARROW-5, #401).
- `my $x :Attr(...) = f()` is a scalar assignment (#401).
- `required => ''`, `'0'`, `0.0` and `undef` are false, as perl reads them
  (#401).
- A list `Returns:` such as `(Name ...)` resolves a type-library name as a
  scalar one does (#401).
- A corrupt declaration-cache entry is re-read rather than a panic, and the
  cache is rebuilt once under a key whose parts cannot cancel (#401).
- A type annotation nested past 64 levels is reported, not a stack overflow
  (#401).
- `arity` counts a method call on a bareword class against a method the class
  inherits, as it already did for one reached through a value: `Child->new(1, 2)`
  where `new` is `Base`'s (#407).
- A closing bracket written on a line of its own stays there when the bracket
  holds a call without parentheses (INDENT-2).
- A blank line after a comment that ends in `{` is kept (BLANK_LINE-2).
- A variable opened at the parser's nesting limit is reported rather than
  aborting the run.
- `camello check --error-on error` wins over an `error-on` in `camello.toml`.
- `exit`, `goto`, `throw` and `->throw` guard like `return` and `die`:
  `exit unless defined $x;` leaves `$x` defined below it (NARROW-5, #384).
- `my $x = shift || 'default'` left unread is an `unused-parameter`, and
  `my $x = shift @list` is no longer taken for a parameter by `arity`
  (DIAG-12b, #384).
- `@_` written in `m'...'` or a `<<'EOT'` body no longer silences `arity`
  (#384).
- `arity` counts an argument that is a repeated string or a choice between two
  single values: `f('-' x 3, 1)`, `f($c ? 1 : 2, 1)` (#384).
- A package spelled with a leading `_` is a class before `->` as it is in
  `bless`: `_Hidden->new` makes an instance of `_Hidden` (#384).
- A list missing its closing bracket, as `[1, 2 3]`, is one parse error, and
  the bracket stays with the list rather than being reported again (#384).
- A call inside `package Foo { ... }` resolves against `Foo`, and a `package`
  statement ends with the block it is written in, for the checker, the LSP's
  definitions and its outline (ANNOT-1a, #384).
- `camello lsp` infers an open buffer's returns from the buffer, not disk, once
  the workspace is indexed, and re-derives the other open files' returns when a
  file changes on disk (#384).
- `lib` and `stubs` in `camello.toml` are relative to the file, so
  `camello check --config-dir DIR` finds them; a bad value in the file is
  reported by its own name rather than as a flag (#384).
- `camello lsp` answers hover and completion while edits are being checked,
  rather than after their debounce (#399).
- `camello lsp` keeps answering after the checker panics, and logs the panic
  (#399).
- Go-to-definition into an open, unsaved file lands on the buffer's line, not
  disk's (#399).
- A `camello.toml` change while the workspace is still being indexed is not
  undone when the first index finishes (#399).
- The VS Code extension makes no new output channel or file watcher on each
  server restart, and the server gets each watched-file event once (#399).

## 0.2.4 — 2026-10-14

### Added

- Walking a directory leaves out what `.gitignore`, `.camelloignore` and
  `--exclude <glob>` say to; `--no-ignore` reads neither file (IGNORE).

### Changed

- Internal cleanup: duplicated code in the parser, the formatter, the checker,
  the language server and the command line is folded together, with no change
  to formatting or diagnostics (#376, #377).
- `camello --version` names a build past a release, as `0.2.3-1-g3fb3a78`, and
  adds `-dirty` when the tree had uncommitted changes.
- Release binaries and the VS Code extension carry a build provenance
  attestation, and releases are immutable; README says how to verify them.

## 0.2.3 — 2026-09-30

`camello format` lays out code differently from 0.2.2, so a file 0.2.2
formatted may change: one-line blocks (NEWLINE-2) and `=>` alignment (#374).

### Changed

- A block written on one line stays on one line however many statements it
  holds, as long as the last one carries no `;` (NEWLINE-2).
- `camello check` prints from `warning` up: `--min-severity` defaults to
  `warning` rather than `info`. `--min-severity info` asks for the advice, and
  `camello lsp` still publishes it by default.

### Fixed

- `f $x - 1` and `print $x - 1` are no longer rewritten to `$x -1`, which perl
  reads as a filehandle followed by `-1` (#375).
- `use Regexp::Common` declares `%RE`, so reading `$RE{net}{IPv4}` is no longer
  an `undeclared-variable`.
- `unknown-method` on a value whose class has a factory `new` — `$u->host`
  where `$u` is annotated `URI` — is an `info` rather than a `warning`
  (DIAG-7a). `URI->host`, which names the package, is unchanged.
- `Returns: boolean` (and `Boolean`) is `Bool`, and `Returns: undef` is
  `Undef`, at any depth (ANNOT-7f).
- `Child` passed where `Parent` was declared is no longer a `type-mismatch`
  when `Child` has a parent the run never read — it may inherit `Parent`
  through it (TYPE-7d).
- An accessor declaration whose name list is not on the page — `ro => [
  @FIELDS ]`, `ro => ACCESSORS()`, `ro => [FF]`, `use Class::Tiny @FIELDS`,
  `rw => \%spec` — leaves the class's attribute set unknown instead of empty,
  so its accessors are no longer reported as methods it does not declare
  (ANNOT-14). A bareword in such a list is a call, the way perl reads one
  written anywhere but before a `=>`.
- A `use`d module that writes a glob into a package it works out at run time —
  `*{"${caller}::$name"} = ...`, how a generator hands methods to its importer
  — is a hole in the importer's method surface, so `unknown-method` there is an
  `info` (DIAG-7a). A glob into a package the source names, `Carp`'s
  `*{"warnings::$_"}` included, is not one.
- A `=>` keeps its alignment when the `[ ]` or `( )` it is the value of holds
  another `=>` on its line (#374).

## 0.2.2 — 2026-09-17

### Added

- The VS Code extension is a release asset, and fetches its own server when
  there is none on `PATH`.
- `Camello: Check Workspace`, a `camello` task type and a `$camello` problem
  matcher: `camello check` over the tree, in the Problems panel.

### Fixed

- `foo $x++` and `f {} ++$x` parse: a `++` or `--` opens an argument only where
  it is written against what follows it.

## 0.2.1 — 2026-09-16

### Fixed

- A chain the writer broke against `->`, on either side of it, keeps its lines
  (NEWLINE-4).
- A bracket written as a list element closes where its siblings are written,
  where the list goes on below it (INDENT-4).
- `try { ... } if $x` parses: a modifier makes it the call to a function named
  `try` that it is.

## 0.2.0 — 2026-09-01

### Added

- **`camello lsp`**, a language server over the machinery that was already here
  (`docs/lsp.md`): diagnostics as you type, hover, method completion after `->`,
  an outline, go-to-definition and whole-file formatting, configured by the
  `[check]` table `camello check` already reads. A VS Code client is in
  `editors/vscode/`.
- The checker runs on a **broken buffer**: a diagnostic whose range meets the
  enclosing statement of a parse error is dropped and the rest is published,
  where `camello check` discards them all.
- Hover answers `Unknown` rather than nothing where there is something it cannot
  type.
- `camello-sema` hands out what its passes already knew: a type side-table
  (`flow::analyse_recording`), a method surface (`Program::methods_of`) and a
  scope table (`ScopeReport::bindings`, `::references`).
- `camello dev index` and `scripts/lsp-bar`, the corpus bars for the server.
- `camello check --group`: one diagnostic per subject per file, with a count.
- `camello check --returns-drift`: the subs whose written `Returns:` and whose
  body disagree (`docs/return-inference.md`).
- `--min-severity`, and `min-severity` in `camello.toml`: print nothing below a
  severity, and do not exit 1 for it.
- `guard-classes` and `read-as` in `camello.toml`: a project's own guard classes,
  and a module of its own that re-exports another's interface.
- `unused-parameter` (`info`), a code of its own for a parameter the body never
  reads.
- `missing-argument` (`error`): a call that omits a name the callee requires.
- `ignored-prototype` (`info`): a method call to a sub declared `()`, which perl
  does not apply the prototype to.
- `unknown-key` for the `Class::Accessor::Lite` constructor, at `warning`.
- `Class::Tiny` and `Class::Tiny::Antlers` are recognised (ANNOT-13), as are the
  `Class::Accessor::Lite` family, `Class::Accessor` with its two speed variants,
  and `use constant` in all three spellings.
- A lazy slot is typed by its builder (ANNOT-10f).
- A class method's `$class` is `ClassName['__PACKAGE__']` and resolves against
  the package's own MRO (INFER-9); a value built from it is a `Self` (INFER-9b).
- A list shape may be an alternation — `(Value, Undef) | (Undef, Error)` is the
  ok-or-error idiom and its slots stay correlated (ANNOT-7e).
- `is_assignable`, the set-inclusion relation beside the `compatible` the checker
  reports against. Nothing reports through it yet.
- Appendix A of `docs/types.md`: everything camello knows by name without
  reading it.

### Changed

- **`camello lint` and `camello typecheck` are one command, `camello check`.**
  Breaking: neither old name is accepted. `--disable` turns a code off, and
  `scripts/corpus-check` takes `--check`.
- `camello.toml` and the tree walk moved into `camello_sema::config` and
  `::workspace`, so the language server reads them under the same rules.
- `unused-variable`, `shadowed-variable` and `unknown-method` are `info` — the
  last unless every `use` in the class's linearisation was read — and
  `maybe-deref` is a `warning` (DIAG-2b, DIAG-3a, DIAG-7a, DIAG-14a).
- `return-mismatch` is always a `warning`: the other side is a comment perl does
  not enforce (ANNOT-7e).
- A diagnostic names the code it is about, not only the type (DIAG-0a).
- An in-place string operator — `s///`, `tr///`, `.=` — leaves a `Str` behind
  (INFER-3d).
- A `goto &NAME` is a tail call, and its answer is the target's.
- A quoted string in a type position is that string, not a class name (TYPE-3a).
- `grep` narrows the list it filters (NARROW-7).
- A condition is read as a tree rather than as a flat scan of the names in it, so
  `if (!$x) { $x->foo }` reports and `$x && $x->foo` no longer does.
- `--returns-drift` reads a `Bool` and an `Enum` loosely (TYPE-5c, TYPE-5e).

### Fixed

- `x=` lexes as one token, taken where the word `x` is; split, it made the whole
  file a parse error.
- The declaration cache's `FORMAT` is bumped: a dependency's bytes do not change
  when camello learns to read them.
- `@ISA` is read in all three of its spellings (METHOD-1a).
- A file's own declarations answer about its own body, instead of a first-wins
  global index a duplicate package could win.
- A package's framework is read from its own imports, not from the file's.
- A dereference names what it dereferences: `$c->{a}{b}` reports `$c`, then
  `$c->{a}`.
- A `Smart::Args` invocant is no longer mistaken for the first named key, and an
  `args my $class` is bound under its own name.
- A value held for its destructor is not an unused variable — the rule is a
  `DESTROY` in the class's linearisation, not a name list (DIAG-12d).
- `# returns:` is a `Returns:`; the keyword is matched without regard to case.
- A discarded slot is still a parameter (INFER-3b), and `@_` read from inside a
  string is `@_` (INFER-3c).
- The methods an attribute generates are callables, so their argument and arity
  are checked; a `predicate` gives back `Bool` and a `clearer` nothing worth
  claiming, and `coerce => 1` widens what goes in and not what comes out.
- A family's head takes everything in its family, so `[1]` is a `Ref`; `Defined`
  and `Value` rule something out instead of being tops beside `Any`.
- A `return` inside an anonymous sub is that sub's.
- A `sub new` with an empty body says nothing about what it constructs, and a
  hand-written one is a constructor only where its body `bless`es or borrows
  `SUPER::`'s.
- A bareword call to a builtin's name is the builtin, unless the name was
  imported.
- `keys` and `values` follow their context instead of being `Int` everywhere, and
  `scalar` reads its argument.
- Arithmetic on two integers is an integer.
- A `method` has the invocant perl gives it, so `$obj->f` is not one argument too
  many.
- The `class` feature's `field` declares its name.
- A name a module exports is a method of every package that `use`s it; a package
  that calls a code generator at file scope is opaque.
- A project's own type library stands behind the annotations that write it,
  `type Foo => as ...` and `intersection` are recognised, and the type DSL is
  gated on a family of imports rather than a list of exporters.
- A `+{ ... }` disambiguator is looked through.
- `optional => 0` in an `args` rule means required, and an `optional` one may be
  passed `undef`.
- `Class::Accessor::Typed` slots are mandatory unless they say otherwise, and
  `(new => 0)` keeps its answer in a file that also says `use Moose`.
- `undef` fits a `Bool` slot.
- The compatibility rules cover `Dict`, `Map`, `Enum` and `RegexpRef`;
  parameterless `Dict`, `Map` and `Tuple` are the unparameterised reference; and
  an `InstanceOf` of a class the run never read says nothing.
- `Class::Accessor::Lite::Lazy`'s `mk_lazy_accessors` and `mk_ro_lazy_accessors`
  read the hashref form.
- A call's arguments are typed once instead of twice; the second walk cost
  2^depth on a nested list operator.
- A `my $name =>` is a key the paren-less call's pair lookahead can see.

## 0.1.1 — 2026-08-27

### Added

- perltidy's `#<<<` / `#>>>` format-skipping markers (VERBATIM-2).
- `--align-use-imports`, hidden and off: line up the import lists of a run of
  `use` or `no` (ALIGNMENT-2).

### Fixed

- A paren-less call no longer pushes the lines under it out of the list they
  belong to.
- A paren-less call whose first argument is a block written across lines no
  longer puts what follows to the right of the brace that closes it.
- An own-line comment before `)`, `]` or `}` is indented with the contents
  (COMMENT-2).
- A group the writer broke across lines without a newline after the opening
  bracket is aligned like any other (ALIGNMENT-1).
- One unparsed source is left alone and exits 1, as a tree of them already was;
  standard input comes back unchanged.
- A paren-less call written as the value of a pair keeps the lines under it at
  the column the list around them hangs from, instead of sending them out to
  the margin.
- A `{ key => ... }` opening a statement is the anonymous hash perl reads it as,
  so its pairs take a line each instead of a continuation indent.
- A wrap inside a block written in an argument list gives its indent level back
  at the block's brace, instead of at the call's closing bracket (INDENT-3).
- A comment written in a gap that takes no space — before `->`, after an opening
  bracket — is indented with the expression around it instead of landing in
  column 0.
- The parentheses of `my (...)` and of a subroutine signature break where the
  writer broke them, like every other bracket (INDENT-2).

### Changed

- An unknown list operator written as the value of a `key => value` pair stops
  before the next pair.

## 0.1.0 — 2026-08-26

The first tag. No changelog was kept before it; `git log` is the record.
