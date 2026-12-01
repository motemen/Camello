//! Type flow (`docs/typecheck.md`, "Inference" and "Diagnostics").
//!
//! Local, forward, and it gives up early. Inference exists for one reason: to
//! give the annotated parts something to check against without asking the user
//! to annotate everything first — so every rule here is written to reach
//! [`Type::Unknown`] rather than to reach an answer, and `Unknown` is never
//! reported against.
//!
//! Four diagnostics come out of it:
//!
//! - `type-mismatch` — a value whose shape contradicts the slot it goes in.
//!   An `error` when the value is a literal or a declaration (the two sides
//!   are both written down) and a `warning` when it is inferred.
//! - `unknown-key` — a key passed to a constructor that declares no such
//!   attribute, or read off a restricted `Dict`.
//! - `unknown-method` — a method on a class that declares none such and has no
//!   unknown ancestor. A `warning`: the class might still be right and the
//!   program wrong about which class it holds.
//! - `maybe-deref` — a `Maybe[...]` used without a narrowing check. The most
//!   useful diagnostic and the most likely false positive, so it is a
//!   `warning` and the narrowing set below is a list rather than a theorem.

use std::collections::{HashMap, HashSet};

use camello_syntax::ast::{self, AstNode, DeclKeyword, Sigil, Variable};
use camello_syntax::lang::{NodeExt, NodeKind, SyntaxNode, TokenExt, TokenKind};
use rowan::{TextRange, TextSize};

use crate::annotate::{ListShape, Returns};
use crate::decl::{Param, ParamSource, Params};
use crate::diag::{Code, Diagnostic, Severity};
use crate::program::{MethodKind, MethodLookup, Program};
use crate::types::Type;

/// What checking one file's bodies found.
#[derive(Debug, Default)]
pub struct Checked {
    pub diagnostics: Vec<Diagnostic>,
    /// The type inferred for every expression the pass typed, when `record`
    /// asked for it, and empty when not.
    pub types: TypeTable,
    /// Declarations of a value held for its destructor, by the range of the
    /// name (`docs/types.md`, DIAG-12d).
    pub guards: Vec<TextRange>,
}

/// Check one file's bodies against everything the program declares.
///
/// `record` keeps the type the walk inferred for every expression it typed
/// (`docs/lsp.md`, "The type side-table"). Off for the CLI and on for an
/// editor's per-file pass: the pass computes these types either way, and the
/// only question is whether they are written down or dropped. One table backs
/// both hover and completion.
#[must_use]
pub fn analyse(root: &SyntaxNode, file: usize, program: &Program, record: bool) -> Checked {
    let mut pass = Pass::new(program, file, record.then(TypeTable::default), None);
    pass.block(root);
    pass.check_annotations();
    Checked {
        diagnostics: pass.diagnostics,
        types: pass.record.unwrap_or_default(),
        guards: pass.guards,
    }
}

/// What the subs named by `only` return, read off their bodies
/// (`docs/return-inference.md`).
///
/// `only` indexes `program.file(file).decls.subs`, and what comes back names
/// the same indexes — the subs that *became known*, so an empty answer is
/// what says a round of the fixpoint changed nothing.
///
/// The same walk as [`analyse`], because the types have to be the ones the
/// checker will read at the call site; the diagnostics it produces on the way
/// are dropped, because the checking pass reports them and an inferred return
/// is never a check on the body it came from (`docs/types.md`, ANNOT-7a).
#[must_use]
pub fn infer_returns(
    root: &SyntaxNode,
    file: usize,
    program: &Program,
    only: &[usize],
) -> Vec<(usize, Returns)> {
    let Some(entry) = program.file(file) else {
        return Vec::new();
    };
    // By name rather than by position, for the reason the language server's
    // decl fingerprint leaves position out: an edit that moves a sub down a
    // line changes no declaration, so the graph is allowed to go on holding
    // the range it had before that edit — and a walk keyed by that range
    // would then match nothing. First wins, the way every other name lookup
    // here reads a redefinition.
    let mut wanted: HashMap<(String, String), usize> = HashMap::new();
    for index in only {
        if let Some(symbol) = entry.decls.subs.get(*index) {
            wanted
                .entry((symbol.package.clone(), symbol.name.clone()))
                .or_insert(*index);
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    let inference = Inference {
        wanted,
        ..Inference::default()
    };
    let mut pass = Pass::new(program, file, None, Some(Box::new(inference)));
    pass.block(root);
    pass.inference.expect("set above").found
}

/// What the walk inferred, kept by range.
///
/// Ranges nest, the way expressions do, and nothing here flattens them: the
/// answer to "what is the type *here*" is the innermost range that has one,
/// which is what [`TypeTable::at`] returns.
#[derive(Debug, Default, Clone)]
pub struct TypeTable {
    /// Every expression the pass typed, in the order it typed them.
    pub types: Vec<(TextRange, Type)>,
    /// Every `->` whose receiver named a class the run knows.
    pub methods: Vec<MethodSite>,
}

/// One resolved `->` call site.
#[derive(Debug, Clone)]
pub struct MethodSite {
    /// The invocant expression: `$obj` in `$obj->name(...)`.
    pub receiver: TextRange,
    /// The method name alone.
    pub method_range: TextRange,
    /// The class the receiver was resolved to.
    pub class: String,
    pub method: String,
    /// The package the call is *written* in, which is what `SUPER::` is
    /// relative to — so a reader of this table resolves the method the same
    /// way the pass did.
    pub from: String,
}

impl TypeTable {
    /// The innermost type known at an offset, or `None` where the checker
    /// knows nothing.
    ///
    /// `Unknown` is not an answer — it is the checker saying it did not
    /// analyse this — so it is skipped rather than returned, which is what
    /// makes hover silent instead of shrugging (`docs/lsp.md`, "Hover").
    #[must_use]
    pub fn at(&self, offset: TextSize) -> Option<(TextRange, &Type)> {
        self.types
            .iter()
            .filter(|(range, ty)| !ty.is_unknown() && range.contains_inclusive(offset))
            .min_by_key(|(range, _)| range.len())
            .map(|(range, ty)| (*range, ty))
    }

    /// The type recorded for exactly this range, latest first.
    ///
    /// Completion asks this way: it has found the receiver by walking tokens,
    /// so it knows the range and wants that expression's own type rather than
    /// whatever encloses it.
    #[must_use]
    pub fn of(&self, range: TextRange) -> Option<&Type> {
        self.types
            .iter()
            .rev()
            .find(|(recorded, ty)| *recorded == range && !ty.is_unknown())
            .map(|(_, ty)| ty)
    }

    /// The `->` call site whose method name covers an offset.
    #[must_use]
    pub fn method_at(&self, offset: TextSize) -> Option<&MethodSite> {
        self.methods
            .iter()
            .find(|site| site.method_range.contains_inclusive(offset))
    }
}

/// What each lexical holds, as far as the walk has got.
#[derive(Debug, Clone, Default)]
struct Env {
    vars: HashMap<(Sigil, String), Type>,
    /// What a condition said about an element reached by constant subscripts
    /// (`$self->{row}`, `$a->[0]`), which is all an element is ever narrowed
    /// by: nothing assigns a type to one (`docs/types.md`, NARROW-9).
    paths: HashMap<Path, Type>,
    /// Variables bound together from one `Either` shape, so that what a
    /// condition says of one picks the alternatives the others come from
    /// (`docs/types.md`, NARROW-10).
    ties: Vec<Tie>,
}

/// `my ($t, $err) = f()` where `f` returns `(Thing, Undef) | (Undef, Err)`:
/// the variables, by position, and the alternatives still possible.
#[derive(Debug, Clone, PartialEq)]
struct Tie {
    vars: Vec<(Sigil, String)>,
    alternatives: Vec<Vec<Type>>,
}

/// A variable and the constant subscripts written after it: `$h->{a}[0]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Path {
    root: (Sigil, String),
    steps: Vec<PathStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PathStep {
    Key(String),
    Index(i64),
}

impl Path {
    fn starts_with(&self, prefix: &Path) -> bool {
        self.root == prefix.root && self.steps.starts_with(&prefix.steps)
    }

    /// The path through each step of a chain, for as long as there is one:
    /// `None` from the first step that is not a constant `->{k}` or `->[0]`.
    /// The diagnostic's subject and the narrowed path come from the same
    /// decomposition, so the two cannot disagree about what was written.
    fn of_chain(chain: &ast::SubscriptChain) -> Vec<Option<Path>> {
        let steps = chain.steps();
        let mut path = Variable::cast(chain.base().clone())
            .filter(|variable| variable.sigil() == Sigil::Scalar && arrowed(steps.first()))
            .and_then(|variable| Some((variable.sigil(), variable.name()?)))
            .map(|root| Path {
                root,
                steps: Vec::new(),
            });
        steps
            .iter()
            .map(|step| {
                let next = match step {
                    ast::Step::Hash { key: Some(key), .. } => Some(PathStep::Key(key.clone())),
                    ast::Step::Array {
                        index: Some(index), ..
                    } => Some(PathStep::Index(*index)),
                    _ => None,
                };
                path = match (path.take(), next) {
                    (Some(mut path), Some(next)) => {
                        path.steps.push(next);
                        Some(path)
                    }
                    _ => None,
                };
                path.clone()
            })
            .collect()
    }

    /// The path a subscript expression names, if it is one.
    fn of(node: &SyntaxNode) -> Option<Path> {
        let chain = ast::SubscriptChain::cast(node.clone())?;
        Path::of_chain(&chain).pop().flatten()
    }

    /// Where an assignment through a chain may have written: the constant
    /// part of it, since `$h->{$k} = ...` may be any key under `$h`.
    fn written_by(chain: &ast::SubscriptChain) -> Option<Path> {
        let root = Variable::cast(chain.base().clone())
            .and_then(|variable| Some((variable.sigil(), variable.name()?)))?;
        let constant = Path::of_chain(chain)
            .into_iter()
            .map_while(|path| path)
            .last();
        Some(constant.unwrap_or(Path {
            root,
            steps: Vec::new(),
        }))
    }
}

impl Env {
    fn get(&self, sigil: Sigil, name: &str) -> Type {
        self.vars
            .get(&(sigil, name.to_string()))
            .cloned()
            .unwrap_or(Type::Unknown)
    }

    fn set(&mut self, sigil: Sigil, name: &str, ty: Type) {
        self.vars.insert((sigil, name.to_string()), ty);
    }

    /// A new value for a variable, which takes with it whatever was known
    /// about the elements under it.
    fn bind(&mut self, sigil: Sigil, name: &str, ty: Type) {
        self.forget(&Path {
            root: (sigil, name.to_string()),
            steps: Vec::new(),
        });
        let key = (sigil, name.to_string());
        self.ties.retain(|tie| !tie.vars.contains(&key));
        self.set(sigil, name, ty);
    }

    /// Keep only the alternatives of each tie holding `sigil name` whose slot
    /// for it `keep` allows, and read the other variables of the tie back off
    /// what is left.
    fn refine(&mut self, sigil: Sigil, name: &str, keep: impl Fn(&Type) -> bool) {
        let key = (sigil, name.to_string());
        let mut updates = Vec::new();
        for tie in &mut self.ties {
            let Some(at) = tie.vars.iter().position(|var| *var == key) else {
                continue;
            };
            let left: Vec<Vec<Type>> = tie
                .alternatives
                .iter()
                .filter(|alternative| keep(&alternative[at]))
                .cloned()
                .collect();
            // Nothing left is a contradiction, which is a reading gone wrong
            // rather than code that cannot run: say nothing.
            if left.is_empty() || left.len() == tie.alternatives.len() {
                continue;
            }
            tie.alternatives = left;
            for (index, var) in tie.vars.iter().enumerate() {
                if index != at {
                    let slot = Type::union(
                        tie.alternatives
                            .iter()
                            .map(|alt| alt[index].clone())
                            .collect(),
                    );
                    updates.push((var.clone(), slot));
                }
            }
        }
        for ((sigil, name), slot) in updates {
            // What was already narrowed out of the variable stays out.
            let slot = if self.get(sigil, &name).is_maybe() {
                slot
            } else {
                slot.without_undef()
            };
            self.set(sigil, &name, slot);
        }
    }

    /// Drop what was known about `path` and every element under it.
    fn forget(&mut self, path: &Path) {
        self.paths.retain(|known, _| !known.starts_with(path));
    }

    fn narrow(&mut self, subject: &Subject, claim: &Claim) {
        match (subject, claim) {
            (Subject::Variable(sigil, name), Claim::Is(ty)) => {
                self.set(*sigil, name, ty.clone());
                if !ty.is_maybe() && !ty.is_unknown() {
                    self.refine(*sigil, name, |slot| *slot != Type::Undef);
                }
            }
            (Subject::Variable(sigil, name), Claim::Falsy) => {
                self.refine(*sigil, name, |slot| !always_true(slot));
            }
            (Subject::Variable(sigil, name), Claim::Undefined) => {
                self.refine(*sigil, name, |slot| slot.is_maybe() || slot.is_unknown());
            }
            (Subject::Path(path), Claim::Is(ty)) => {
                self.paths.insert(path.clone(), ty.clone());
            }
            (Subject::Path(_), _) => {}
        }
    }

    /// What the walk knows of `subject` here.
    fn get_subject(&self, subject: &Subject, fallback: impl FnOnce() -> Type) -> Type {
        match subject {
            Subject::Variable(sigil, name) => self.get(*sigil, name),
            Subject::Path(path) => self.paths.get(path).cloned().unwrap_or_else(fallback),
        }
    }

    /// What both branches agree on, which is the union of what each says.
    ///
    /// A path one side never narrowed is that side's un-narrowed type, which
    /// is the one the walk recomputes without it, so only a path both sides
    /// narrowed survives.
    fn join(&mut self, other: &Env) {
        for (key, ty) in &other.vars {
            let merged = match self.vars.get(key) {
                Some(mine) => Type::union(vec![mine.clone(), ty.clone()]),
                None => ty.clone(),
            };
            self.vars.insert(key.clone(), merged);
        }
        self.paths.retain(|path, mine| match other.paths.get(path) {
            Some(theirs) => {
                *mine = Type::union(vec![mine.clone(), theirs.clone()]);
                true
            }
            None => false,
        });
        // A tie both sides kept is still one, over what either left possible.
        self.ties.retain_mut(|tie| {
            let Some(theirs) = other.ties.iter().find(|theirs| theirs.vars == tie.vars) else {
                return false;
            };
            for alternative in &theirs.alternatives {
                if !tie.alternatives.contains(alternative) {
                    tie.alternatives.push(alternative.clone());
                }
            }
            true
        });
    }
}

/// Whether every value of `ty` is true: a reference always is.
fn always_true(ty: &Type) -> bool {
    match ty {
        Type::Union(members) => members.iter().all(always_true),
        other => is_reference(other),
    }
}

/// What a named argument is checked against: a constructor's attribute or a
/// sub's named parameter.
struct NamedSlot {
    ty: Type,
    /// How a diagnostic names the argument.
    what: String,
    /// Whether passing `undef` is allowed outright (Smart::Args, for an
    /// optional parameter).
    undef_ok: bool,
}

/// A call's arguments, each typed exactly once.
///
/// [`Pass::type_of`] walks the whole subtree under the node it is handed, so
/// asking it a second time for the same argument is not a lookup — it is the
/// walk again. A Perl list operator swallows everything to its right, so
/// `type Row => as Dict ['a' => header Str, 'b' => header Str, ...]` is not a
/// flat list of a hundred entries but a hundred nested calls, and a second
/// walk per level costs 2^depth. That is what turned a 100-key `Dict` from a
/// file that takes a moment into a run that does not end.
struct Typed<'a> {
    nodes: &'a [SyntaxNode],
    types: Vec<Type>,
}

impl<'a> Typed<'a> {
    /// The type of the argument in position `index`.
    fn nth(&self, index: usize) -> Type {
        self.types.get(index).cloned().unwrap_or(Type::Unknown)
    }

    /// The type of one of the argument nodes, found by identity: the value of
    /// a `key => value` pair is one of the elements, so a caller holding
    /// [`ast::Arg`]s reaches its type through here rather than typing it again.
    fn of(&self, node: &SyntaxNode) -> Option<Type> {
        self.nodes
            .iter()
            .position(|argument| argument == node)
            .map(|index| self.nth(index))
    }
}

struct Pass<'a> {
    program: &'a Program,
    file: usize,
    env: Env,
    diagnostics: Vec<Diagnostic>,
    package: String,
    /// What the sub being walked said it returns.
    returns: Returns,
    /// Where the inferred types go when an editor asked for them, and `None`
    /// when nobody did (`docs/lsp.md`, "The type side-table").
    record: Option<TypeTable>,
    /// Where the return walk collects, and `None` when the pass is checking
    /// bodies rather than reading returns off them.
    inference: Option<Box<Inference>>,
    /// The list shape of the last call this pass resolved, with the range of
    /// the call it belongs to.
    ///
    /// `type_of` answers in scalar context by contract (INFER-6a), and this is
    /// how [`Pass::shape_of`] gets the other half of the same lookup without
    /// walking the call a second time — which over a nested list operator
    /// would cost 2^depth. The range is what makes it safe to read: a call
    /// that took one of the early paths out of [`Pass::call`] left somebody
    /// else's shape here, and the answer is only this node's if it says so.
    call_shape: Option<(TextRange, ListShape)>,
    /// The call whose value is an instance of the *invocant's* class rather
    /// than of a class named outright: `$class->new`, `$self->clone`
    /// (`docs/types.md`, INFER-9b). Read by [`Pass::read_site`], and read by
    /// range for the same reason [`Pass::call_shape`] is — the marker is one
    /// node's and the next call overwrites it.
    self_call: Option<TextRange>,
    /// Declarations of a value held for its destructor (`docs/types.md`,
    /// DIAG-12d), by the range of the name. The scope pass reports what is
    /// never read and has no types to decide this with, so the answer is
    /// carried out of here and applied to its diagnostics.
    guards: Vec<TextRange>,
    /// Calls into a sub whose return only the cross-file walk could answer,
    /// in a run that skipped it (`Program::returns_partial`).
    unanswered_calls: Vec<TextRange>,
}

impl<'a> Pass<'a> {
    fn new(
        program: &'a Program,
        file: usize,
        record: Option<TypeTable>,
        inference: Option<Box<Inference>>,
    ) -> Self {
        Pass {
            program,
            file,
            env: Env::default(),
            diagnostics: Vec::new(),
            package: "main".to_string(),
            returns: Returns::default(),
            record,
            inference,
            call_shape: None,
            self_call: None,
            guards: Vec::new(),
            unanswered_calls: Vec::new(),
        }
    }

    /// Note a call whose return the skipped cross-file walk would have
    /// answered: what it hands back may be an object held for its
    /// destructor, and nobody here can say it is not.
    fn note_unanswered(&mut self, node: &SyntaxNode, returns: &crate::annotate::Returns) {
        if self.program.returns_partial() && returns.is_unresolved() {
            self.unanswered_calls.push(node.text_range());
        }
    }
}

/// What an enclosing sub's walk had going when a nested one interrupted it.
type Saved = (Sites, Tail, Invocant, HashSet<String>);

/// The return walk's state (`docs/return-inference.md`, "Sites").
#[derive(Debug, Default)]
struct Inference {
    /// The subs the walk was asked about, by package and name.
    wanted: HashMap<(String, String), usize>,
    /// What each of them turned out to return.
    found: Vec<(usize, Returns)>,
    /// The sites of the sub being walked — reset on entry to a sub, so that a
    /// `return` inside a callback is the callback's.
    sites: Sites,
    /// What the statement just walked leaves as the sub's value.
    tail: Tail,
    /// How the sub being walked names the value it was called on.
    invocant: Invocant,
    /// The lexicals holding a value built from the invocant, by name without
    /// the sigil. `my $self = $class->new; ...; return $self` is the shape
    /// every hand-written constructor has, and the marker on the *call* is
    /// gone by the time the `return` is read (`docs/types.md`, INFER-9b).
    self_vars: HashSet<String>,
}

/// Every place a value leaves one sub, as the walk collected them.
#[derive(Debug, Default, Clone)]
struct Sites {
    /// The scalar type of each.
    scalar: Vec<Type>,
    /// The list shape of each. The two halves are independent: `return @x`
    /// sinks the scalar one and not the list one, and `return $obj->maybe` —
    /// a method with a scalar type and no shape — sinks the list one and not
    /// the scalar one.
    list: Vec<ListShape>,
    /// Whether one of them was the invocant.
    invocant: bool,
    /// A `goto` hands the call over to another sub, and what comes back is
    /// that sub's answer to a question this walk never asked.
    opaque: bool,
}

impl Sites {
    /// The join of every site, and `Unknown` if any site is
    /// (`docs/return-inference.md`, "What is being built").
    ///
    /// Not a precision choice but the reason the feature can be shipped at
    /// all: a partial join — `Str` from the two sites that were typed,
    /// ignoring the third — is a type the program does not have, and it would
    /// be reported at every call site.
    fn joined(&self, tail: &Tail, package: &str) -> Returns {
        if self.opaque {
            return Returns::default();
        }
        let mut sites = self.clone();
        // A loop, a bare block, a `package`, a nested `sub`, an empty body —
        // and an `if` chain with no `else`, whose false value is its
        // condition's.
        if !sites.push_tail(tail) {
            sites.push(Type::Unknown, ListShape::Unknown, false);
        }
        let scalar = Type::union(sites.scalar);
        Returns::inferred(
            scalar.clone(),
            join_shapes(sites.list),
            sites.invocant && holds_own_class(&scalar, package),
        )
    }

    /// One more site.
    fn push(&mut self, ty: Type, shape: ListShape, invocant: bool) {
        self.scalar.push(ty);
        self.list.push(shape);
        self.invocant |= invocant;
    }

    /// What a tail leaves, as one more site — and `false`, adding nothing,
    /// when the tail is opaque, which each caller reads its own way. A
    /// `return` or a `die` adds nothing either: counted already, or never
    /// read.
    fn push_tail(&mut self, tail: &Tail) -> bool {
        match tail {
            Tail::Value {
                ty,
                shape,
                invocant,
            } => {
                self.push(ty.clone(), shape.clone(), *invocant);
                true
            }
            Tail::Left => true,
            Tail::Opaque => false,
        }
    }
}

/// The join of every list shape, and `Unknown` for none.
fn join_shapes(shapes: Vec<ListShape>) -> ListShape {
    shapes
        .into_iter()
        .reduce(ListShape::join)
        .unwrap_or(ListShape::Unknown)
}

/// What the statement just walked leaves as the value of the sub it is in.
///
/// The tail is a site because `sub name { $_[0]->{name} }` is how half the
/// accessors in a corpus are written, and it is what makes a tail-only setter
/// — `sub set_x { $_[0]->{x} = $_[1] }` — return what it was assigned, which
/// is what perl does.
#[derive(Debug, Clone, Default)]
enum Tail {
    /// An expression statement, and this is what it evaluated to — read as a
    /// site, so the invocant marker is the tail's too: `sub build { my $self
    /// = shift; ...; $self }` is the same builder as the one that writes the
    /// `return` out.
    Value {
        ty: Type,
        shape: ListShape,
        invocant: bool,
    },
    /// A `return` or a `die`, whose site the walk has counted already.
    Left,
    /// Anything else, including a body with no statements in it.
    #[default]
    Opaque,
}

/// How the sub being walked names the value it was called on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Invocant {
    /// Its parameter list does not say it is a method.
    #[default]
    None,
    /// `$self`, or whatever the first parameter is called, without the sigil.
    Named(String),
    /// The sub unpacks nothing, so `$_[0]` is the invocant. This is the half
    /// of the rule the corpus is expected to argue with: a sub that hands
    /// back `$_[0]` and is *not* a method is told it returns an instance of
    /// the package it was written in.
    Implicit,
}

impl Invocant {
    fn of(params: &Params) -> Self {
        match params {
            Params::Positional {
                params,
                invocant: true,
                ..
            } => params.first().map_or(Invocant::None, |param| {
                Invocant::Named(param.name.trim_start_matches('$').to_string())
            }),
            // `args` binds the invocant under the name it was written as,
            // which is `$class` as often as it is `$self`.
            Params::Named {
                invocant: Some(name),
                ..
            } => Invocant::Named(name.trim_start_matches('$').to_string()),
            Params::Unknown => Invocant::Implicit,
            _ => Invocant::None,
        }
    }
}

impl Pass<'_> {
    /// Every class named in an annotation, against what the program declares.
    ///
    /// The Str-as-class reading makes a typo in a type name (`'Srt'`) into an
    /// `InstanceOf['Srt']` — resolvable to nothing, hence `Unknown`, hence
    /// silent. This is what catches it, at the cost of firing on every class
    /// from a dependency the run could not resolve, which is why it is `info`
    /// (`docs/typecheck.md`, "Open questions").
    fn check_annotations(&mut self) {
        let Some(entry) = self.program.file(self.file) else {
            return;
        };
        for annotated in &entry.decls.annotations {
            let mut unknown = Vec::new();
            collect_classes(&annotated.ty, &mut unknown);
            for name in unknown {
                if self.program.knows_package(&name) {
                    continue;
                }
                self.diagnostics.push(Diagnostic::new(
                    Code::UnknownType,
                    annotated.range,
                    format!("type or class `{name}` is not known to the program"),
                ));
            }
        }
    }

    // ----- statements -----

    fn block(&mut self, node: &SyntaxNode) {
        for child in node.children() {
            self.statement(&child);
        }
    }

    fn statement(&mut self, node: &SyntaxNode) {
        // Every statement says what it leaves behind; the ones that leave a
        // value say so below, and everything else is opaque by not saying.
        self.set_tail(Tail::Opaque);
        match node.node_kind() {
            NodeKind::PACKAGE_STMT => {
                if let Some(name) =
                    ast::PackageStmt::cast(node.clone()).and_then(|view| view.name())
                {
                    self.package = name;
                }
                if let Some(block) = ast::PackageStmt::cast(node.clone()).and_then(|v| v.block()) {
                    self.block(block.syntax());
                }
            }
            NodeKind::SUB_DEF => self.sub(node),
            NodeKind::VAR_DECL_STMT | NodeKind::EXPR_STMT => {
                self.expression_statement(node);
            }
            NodeKind::IF_STMT => self.if_statement(node),
            NodeKind::LOOP_STMT => self.loop_statement(node),
            NodeKind::BLOCK => {
                let saved = self.env.clone();
                self.block(node);
                self.env = saved;
            }
            _ => {
                for child in node.children() {
                    self.statement(&child);
                }
            }
        }
    }

    fn sub(&mut self, node: &SyntaxNode) {
        let definition = ast::SubDef::cast(node.clone()).expect("kind checked");
        let Some(body) = definition.body() else {
            return;
        };
        let saved = std::mem::take(&mut self.env);
        let saved_returns = std::mem::take(&mut self.returns);

        // The sub's own parameters are the one place a body starts with types
        // rather than earning them. Asked of this file first: the body being
        // walked is this file's, and so are the annotations that type it
        // (`Program::sub_in`).
        let mut invocant = Invocant::None;
        if let Some(symbol) = definition
            .name_text()
            .and_then(|name| self.program.sub_in(self.file, &self.package, &name))
        {
            self.returns = symbol.returns.clone();
            invocant = Invocant::of(&symbol.params);
            bind_params(&mut self.env, &symbol.params, &self.package);
        }
        let sites = self.enter_sub(invocant);
        self.block(body.syntax());
        self.leave_sub(definition.name_text(), sites);
        self.env = saved;
        self.returns = saved_returns;
    }

    /// Put the enclosing sub's sites aside: a `return` in here is this sub's.
    fn enter_sub(&mut self, invocant: Invocant) -> Option<Box<Saved>> {
        let inference = self.inference.as_mut()?;
        Some(Box::new((
            std::mem::take(&mut inference.sites),
            std::mem::take(&mut inference.tail),
            std::mem::replace(&mut inference.invocant, invocant),
            std::mem::take(&mut inference.self_vars),
        )))
    }

    /// Apply the site table to what the body left, and give the enclosing sub
    /// its sites back.
    ///
    /// `name` is the sub's own, which is how the declaration pass named it;
    /// `None` is an anonymous sub, which nothing asked about.
    fn leave_sub(&mut self, name: Option<String>, saved: Option<Box<Saved>>) {
        let Some(saved) = saved else { return };
        let package = self.package.clone();
        let key = name.map(|name| (package.clone(), name));
        let inference = self.inference.as_mut().expect("saved implies collecting");
        if let Some(index) = key.and_then(|key| inference.wanted.get(&key).copied()) {
            let returns = inference.sites.joined(&inference.tail, &package);
            // Only what became known: an answer of `Unknown` is the round
            // saying it has nothing to install, and installing it would make
            // every round look like progress.
            if !returns.is_unresolved() {
                inference.found.push((index, returns));
            }
        }
        let (sites, tail, invocant, self_vars) = *saved;
        inference.sites = sites;
        inference.tail = tail;
        inference.invocant = invocant;
        inference.self_vars = self_vars;
    }

    /// Remember, or forget, that a lexical holds a value built from the
    /// invocant (`docs/types.md`, INFER-9b).
    fn note_self_var(&mut self, name: &str, carries: bool) {
        let Some(inference) = &mut self.inference else {
            return;
        };
        if carries {
            inference.self_vars.insert(name.to_string());
        } else {
            inference.self_vars.remove(name);
        }
    }

    /// Note what the statement just walked leaves as the sub's value.
    fn set_tail(&mut self, tail: Tail) {
        if let Some(inference) = &mut self.inference {
            inference.tail = tail;
        }
    }

    fn expression_statement(&mut self, node: &SyntaxNode) {
        let value = self.statement_parts(node);
        // A guard narrows what follows it: `$x or die;` is how half the corpus
        // turns a `Maybe` into a value. A guard written with a modifier —
        // `return unless defined $x;` — was read by `statement_parts`.
        self.apply_guard(node);
        if self.inference.is_some() {
            // A modified statement falls through to the value of its own
            // condition when the condition does not hold, so `$h{k} = 1 if
            // $ok` is not a tail this walk can read — and neither is `return
            // 1 if $ok`, whose `return` is a site of its own regardless.
            let tail = if node
                .children()
                .any(|child| child.node_kind() == NodeKind::STMT_MODIFIER)
            {
                Tail::Opaque
            } else if sole_expression(node).is_some_and(|expression| leaves(&expression)) {
                Tail::Left
            } else {
                match value {
                    Some((expression, ty)) => {
                        let (ty, invocant) = self.read_site(&expression, ty);
                        let shape = self.shape_site(&expression, ty.clone());
                        Tail::Value {
                            ty,
                            shape,
                            invocant,
                        }
                    }
                    None => Tail::Opaque,
                }
            };
            self.set_tail(tail);
        }
    }

    /// Walk a statement's expression and its modifier, and return the
    /// expression with its type.
    ///
    /// perl tests a modifier before it runs the statement, so the statement is
    /// read under what its condition said: `$x->foo if $x` calls only where
    /// `$x` held, as `if ($x) { $x->foo }` does. Below the statement the two
    /// ways it went are joined, as an `if` joins its branches — or, where the
    /// statement leaves, only the way it did not run is left.
    fn statement_parts(&mut self, node: &SyntaxNode) -> Option<(SyntaxNode, Type)> {
        let modifier = node
            .children()
            .find(|child| child.node_kind() == NodeKind::STMT_MODIFIER);
        let narrowed = modifier.as_ref().and_then(|modifier| {
            let runs_where_held = modifier_runs_where_held(node, modifier)?;
            Some((modifier, modifier.children().next()?, runs_where_held))
        });
        let Some((modifier, condition, runs_where_held)) = narrowed else {
            let mut value = None;
            for child in node.children() {
                let ty = self.type_of(&child);
                if child.node_kind() != NodeKind::STMT_MODIFIER {
                    value = Some((child, ty));
                }
            }
            return value;
        };

        self.expression(modifier);
        let facts = narrowing(&self.env, &condition);
        let (mut runs, mut skips) = (self.env.clone(), self.env.clone());
        facts.apply_true(&mut runs);
        facts.apply_false(&mut skips);
        if !runs_where_held {
            std::mem::swap(&mut runs, &mut skips);
        }
        self.env = runs;
        let mut value = None;
        for child in node.children() {
            if child.node_kind() != NodeKind::STMT_MODIFIER {
                let ty = self.type_of(&child);
                value = Some((child, ty));
            }
        }
        if statement_body(node).is_some_and(|body| self.leaves_below(&body)) {
            self.env = skips;
        } else {
            self.env.join(&skips);
        }
        value
    }

    fn if_statement(&mut self, node: &SyntaxNode) {
        let before = self.env.clone();
        let mut after: Option<Env> = None;
        let mut condition_seen = false;
        // What a branch below this condition starts from. The block that
        // follows a condition runs where it held; everything after runs where
        // it did not, and reading both sides off one condition is what makes
        // `unless (defined $x) { ... } else { ... }` narrow the `else`.
        let mut otherwise = before.clone();
        let negated = ast::tokens(node).any(|token| token.token_kind() == TokenKind::UNLESS_KW);
        // What each branch leaves as the sub's value, for the tail of a chain
        // that is the last statement of a body.
        let mut tails: Vec<Tail> = Vec::new();
        let mut has_else = false;

        for child in node.children() {
            match child.node_kind() {
                NodeKind::BLOCK => self.branch(&child, &otherwise, &mut tails, &mut after),
                NodeKind::ELSIF_CLAUSE | NodeKind::ELSE_CLAUSE => {
                    has_else |= child.node_kind() == NodeKind::ELSE_CLAUSE;
                    self.env = otherwise.clone();
                    let mut clause_seen = false;
                    for inner in child.children() {
                        if inner.node_kind() == NodeKind::BLOCK {
                            self.branch(&inner, &otherwise, &mut tails, &mut after);
                        } else {
                            self.expression(&inner);
                            // An `elsif` carries a condition of its own, and
                            // it narrows the block it belongs to.
                            if !clause_seen && child.node_kind() == NodeKind::ELSIF_CLAUSE {
                                clause_seen = true;
                                let facts = narrowing(&self.env, &inner);
                                let mut yes = self.env.clone();
                                facts.apply_true(&mut yes);
                                facts.apply_false(&mut otherwise);
                                self.env = yes;
                            }
                        }
                    }
                }
                _ if !condition_seen => {
                    condition_seen = true;
                    self.expression(&child);
                    let facts = narrowing(&self.env, &child);
                    let (mut yes, mut no) = (before.clone(), before.clone());
                    facts.apply_true(&mut yes);
                    facts.apply_false(&mut no);
                    // `unless` runs its block where the condition did *not*
                    // hold, which is the other side of the same read.
                    if negated {
                        std::mem::swap(&mut yes, &mut no);
                    }
                    self.env = yes;
                    otherwise = no;
                }
                _ => self.expression(&child),
            }
        }

        // Below the chain is what each branch that came back left, joined —
        // and, with no `else`, the way past every condition, where each said
        // what it says when it did not hold: `if (!$x) { return }` leaves `$x`
        // defined.
        if !has_else {
            match &mut after {
                Some(ended) => ended.join(&otherwise),
                None => after = Some(otherwise),
            }
        }
        self.env = after.unwrap_or(before);
        if self.inference.is_some() {
            self.set_tail(join_tails(&tails, has_else));
        }
    }

    /// One block of an `if` chain: walked, its tail kept, and what it left
    /// joined into `after` before the next branch starts from `otherwise`.
    fn branch(
        &mut self,
        block: &SyntaxNode,
        otherwise: &Env,
        tails: &mut Vec<Tail>,
        after: &mut Option<Env>,
    ) {
        self.set_tail(Tail::Opaque);
        self.block(block);
        tails.extend(self.tail());
        let ended = std::mem::replace(&mut self.env, otherwise.clone());
        // A branch that leaves takes nothing below the chain with it.
        if self.block_leaves(block) {
            return;
        }
        match after {
            Some(env) => env.join(&ended),
            None => *after = Some(ended),
        }
    }

    /// What the statement just walked left, for a caller collecting branches.
    fn tail(&self) -> Option<Tail> {
        self.inference
            .as_ref()
            .map(|inference| inference.tail.clone())
    }

    fn loop_statement(&mut self, node: &SyntaxNode) {
        let saved = self.env.clone();
        // `while (COND)` runs its body only where COND held and `until (COND)`
        // only where it did not; the condition is tested again before every
        // pass, so what it says holds at the top of each.
        let runs_where_held = ast::tokens(node).find_map(|token| match token.token_kind() {
            TokenKind::WHILE_KW => Some(true),
            TokenKind::UNTIL_KW => Some(false),
            _ => None,
        });
        for child in node.children() {
            match child.node_kind() {
                NodeKind::BLOCK => self.block(&child),
                NodeKind::FOREACH_HEADER => {
                    // `foreach my $x (@list)` binds the element type, and the
                    // header is one of the places list context is written
                    // down: `foreach my $row ($self->rows)` reads the shape
                    // where reading the scalar type gave `Unknown`.
                    let element = child
                        .children()
                        .find(|inner| inner.node_kind() != NodeKind::VAR_DECL)
                        .map(|inner| Type::union(self.shape_of(&inner).members()))
                        .unwrap_or(Type::Unknown);
                    if let Some(declaration) = child.children().find_map(ast::VarDecl::cast) {
                        for target in declaration.targets() {
                            if let Some(name) = target.name() {
                                self.env.bind(target.sigil(), &name, element.clone());
                            }
                        }
                    }
                }
                NodeKind::PAREN_EXPR if runs_where_held.is_some() => {
                    self.expression(&child);
                    let facts = narrowing(&self.env, &child);
                    if runs_where_held == Some(true) {
                        facts.apply_true(&mut self.env);
                    } else {
                        facts.apply_false(&mut self.env);
                    }
                }
                _ => self.expression(&child),
            }
        }
        // A loop is widened to the join of its body: whatever it left behind
        // may or may not have happened.
        let ended = std::mem::replace(&mut self.env, saved);
        self.env.join(&ended);
    }

    /// `return unless $x;`, `$x or die;`, `die unless defined $x;` — a
    /// statement whose whole job is to leave `$x` defined below it.
    ///
    /// Only the statement's own two parts are read: its modifier and its
    /// expression. A `return` or an `unless` inside an anonymous sub or an
    /// `eval` it holds leaves that sub or that `eval`, not this statement.
    fn apply_guard(&mut self, statement: &SyntaxNode) {
        let Some((condition, held)) = self.guard_condition(statement) else {
            return;
        };
        let facts = narrowing(&self.env, &condition);
        if held {
            facts.apply_true(&mut self.env);
        } else {
            facts.apply_false(&mut self.env);
        }
    }

    /// What a guard statement tested, and whether it held below the statement.
    ///
    /// `COND or return` means "below here, COND held". Reading the whole
    /// statement instead — as a flat scan of every variable in it did — narrows
    /// on the strength of names the guard never tested. The same guard written
    /// with a modifier, `return unless COND`, is read with every other modifier
    /// (`Pass::statement_parts`).
    fn guard_condition(&self, statement: &SyntaxNode) -> Option<(SyntaxNode, bool)> {
        if statement
            .children()
            .any(|child| child.node_kind() == NodeKind::STMT_MODIFIER)
        {
            return None;
        }
        // The left side of `COND or die` is the part that has to have held for
        // the statement below it to be reached.
        let view = ast::BinaryExpr::cast(statement_body(statement)?)?;
        if !matches!(
            view.operator(),
            Some(TokenKind::OR_KW | TokenKind::LOGICAL_OR)
        ) {
            return None;
        }
        if !self.leaves_below(&view.right()?) {
            return None;
        }
        Some((view.left()?, true))
    }

    /// Whether control does not come back from an expression to the statement
    /// after it. `next` and `last` leave what is below a guard as surely as
    /// `return` does, though not the sub; so does a call to a sub that never
    /// returns (`SubDecl::never_returns`).
    fn leaves_below(&self, node: &SyntaxNode) -> bool {
        if leaves(node) {
            return true;
        }
        if let Some(call) = ast::Call::cast(node.clone()) {
            return match call.callee_name().as_deref() {
                Some("next" | "last") => true,
                Some(name) => self
                    .program
                    .resolve_call(self.file, u32::from(node.text_range().start()), name)
                    .is_some_and(|symbol| symbol.never_returns),
                None => false,
            };
        }
        if let Some(call) = ast::MethodCall::cast(node.clone()) {
            return self.method_never_returns(&call);
        }
        // `COND or do { warn ...; return }`: a `do` block leaves with its
        // last statement.
        node.node_kind() == NodeKind::DO_BLOCK_EXPR
            && node
                .children()
                .find(|child| child.node_kind() == NodeKind::BLOCK)
                .is_some_and(|block| self.block_leaves(&block))
    }

    /// Whether a method call resolves to a sub that never returns:
    /// `Foo->fail` or `$self->fail` with `sub fail { die ... }`.
    ///
    /// The invocant is read off the environment rather than typed again, so
    /// that asking does not report anything about it a second time; an
    /// invocant that is not a bareword or a plain variable says nothing.
    // GUESS: an instance's method is the one its declared class resolves to.
    // Evidence: the same reading every other method call gets.
    // Wrong: a subclass that overrides it with one that returns falls through
    // to the line below with the guard's condition taken as held.
    fn method_never_returns(&self, call: &ast::MethodCall) -> bool {
        let (Some(invocant), Some(method)) = (call.invocant(), call.method_name()) else {
            return false;
        };
        let class = bareword_class(&invocant).or_else(|| {
            let variable = Variable::cast(invocant)?;
            match self
                .env
                .get(variable.sigil(), &variable.name()?)
                .without_undef()
            {
                Type::InstanceOf(class) | Type::ClassName(Some(class)) => Some(class),
                _ => None,
            }
        });
        class.is_some_and(|class| {
            matches!(
                self.program.resolve_method_from(&class, &method, &self.package),
                MethodLookup::Found(MethodKind::Sub(symbol)) if symbol.never_returns
            )
        })
    }

    /// Whether a block's last statement leaves, unconditionally. A last
    /// statement that carries a modifier may fall through, and so does not
    /// count.
    fn block_leaves(&self, block: &SyntaxNode) -> bool {
        block
            .children()
            .last()
            .filter(|last| last.node_kind() == NodeKind::EXPR_STMT)
            .and_then(|last| sole_expression(&last))
            .is_some_and(|expression| self.leaves_below(&expression))
    }

    // ----- expressions -----

    fn expression(&mut self, node: &SyntaxNode) {
        let _ = self.type_of(node);
    }

    /// The type of an expression in scalar context, checking what it holds on
    /// the way down.
    ///
    /// The recording is here rather than at each arm because this is the one
    /// door every expression goes through, so a table built here covers
    /// exactly what the pass typed and cannot drift from it.
    fn type_of(&mut self, node: &SyntaxNode) -> Type {
        let ty = self.infer(node);
        if let Some(table) = &mut self.record {
            table.types.push((node.text_range(), ty.clone()));
        }
        ty
    }

    fn infer(&mut self, node: &SyntaxNode) -> Type {
        match node.node_kind() {
            NodeKind::LITERAL => literal_type(node),
            NodeKind::Q_EXPR | NodeKind::QQ_EXPR | NodeKind::HEREDOC_EXPR | NodeKind::QX_EXPR => {
                Type::Str
            }
            NodeKind::QR_EXPR => Type::RegexpRef,
            NodeKind::ANON_SUB_EXPR => {
                if let Some(body) = ast::AnonSubExpr::cast(node.clone()).and_then(|v| v.body()) {
                    let saved = self.env.clone();
                    // A `return` in here is this sub's, not the enclosing
                    // one's, and nothing annotates an anonymous sub — so the
                    // `Returns:` above the sub it is written in has to be put
                    // down before the body is walked. Left standing, `sub f {
                    // my $cb = sub { return [1] }; ... }` reported the
                    // callback's `return` against `f`'s declared type.
                    let saved_returns = std::mem::take(&mut self.returns);
                    let sites = self.enter_sub(Invocant::None);
                    self.block(body.syntax());
                    self.leave_sub(None, sites);
                    self.returns = saved_returns;
                    self.env = saved;
                }
                Type::CodeRef
            }
            NodeKind::ANON_ARRAY => {
                let view = ast::AnonArray::cast(node.clone()).expect("kind checked");
                // Every element read in list context and flattened, so that
                // `[ $self->rows ]` is an `ArrayRef[Row]` rather than an
                // `ArrayRef[Unknown]`.
                let members: Vec<Type> = view
                    .elements()
                    .iter()
                    .flat_map(|element| self.shape_of(element).members())
                    .collect();
                if members.is_empty() {
                    Type::ArrayRef(Box::new(Type::Unknown))
                } else {
                    Type::ArrayRef(Box::new(Type::union(members)))
                }
            }
            NodeKind::ANON_HASH => self.anon_hash(node),
            // `+{ ... }` is the hashref it wraps, and `+(...)` the list.
            NodeKind::PREFIX_EXPR if ast::without_plus(node) != *node => {
                self.type_of(&ast::without_plus(node))
            }
            NodeKind::REFERENCE_EXPR => {
                let inner = node.children().next();
                match inner
                    .as_ref()
                    .and_then(|inner| Variable::cast(inner.clone()))
                {
                    Some(variable) => {
                        let name = variable.name().unwrap_or_default();
                        let inner_type = self.env.get(variable.sigil(), &name);
                        match variable.sigil() {
                            Sigil::Array => Type::ArrayRef(Box::new(element_of(&inner_type))),
                            Sigil::Hash => Type::HashRef(Box::new(Type::Unknown)),
                            Sigil::Code => Type::CodeRef,
                            _ => Type::ScalarRef(Box::new(inner_type)),
                        }
                    }
                    None => {
                        if let Some(inner) = inner {
                            self.expression(&inner);
                        }
                        Type::Ref
                    }
                }
            }
            NodeKind::SCALAR_VAR
            | NodeKind::ARRAY_VAR
            | NodeKind::HASH_VAR
            | NodeKind::CODE_VAR
            | NodeKind::TYPEGLOB_VAR
            | NodeKind::ARRAY_LAST_INDEX => {
                let variable = Variable::cast(node.clone()).expect("kind checked");
                match variable.name() {
                    Some(name) => self.env.get(variable.sigil(), &name),
                    None => Type::Unknown,
                }
            }
            NodeKind::ASSIGN_EXPR => self.assignment(node),
            NodeKind::MATCH_EXPR => self.match_expression(node),
            NodeKind::METHOD_CALL_EXPR => self.method_call(node),
            NodeKind::CALL_EXPR | NodeKind::LIST_CALL_EXPR | NodeKind::CODE_CALL_EXPR => {
                self.call(node)
            }
            NodeKind::HASH_SUBSCRIPT_EXPR
            | NodeKind::ARRAY_SUBSCRIPT_EXPR
            | NodeKind::POSTFIX_DEREF_EXPR => self.subscript(node),
            NodeKind::PAREN_EXPR => {
                let inner = ast::ParenExpr::cast(node.clone()).and_then(|view| view.inner());
                match inner {
                    Some(inner) => self.type_of(&inner),
                    None => Type::Unknown,
                }
            }
            NodeKind::LIST_EXPR => {
                let mut last = Type::Unknown;
                for child in node.children() {
                    last = self.type_of(&child);
                }
                // A list in scalar context is not its last element in general,
                // and nothing here needs it to be.
                if node.children().count() > 1 {
                    Type::Unknown
                } else {
                    last
                }
            }
            NodeKind::BINARY_EXPR => self.binary(node),
            // Each branch is read under what the condition said on its side,
            // as an `if` reads its blocks: `$x ? $x->foo : undef`.
            NodeKind::TERNARY_EXPR => {
                let mut children = node.children();
                let Some(condition) = children.next() else {
                    return Type::Unknown;
                };
                self.expression(&condition);
                let facts = narrowing(&self.env, &condition);
                let mut sides = [self.env.clone(), self.env.clone()];
                facts.apply_true(&mut sides[0]);
                facts.apply_false(&mut sides[1]);
                let mut branches = Vec::new();
                let mut ended: Option<Env> = None;
                for (child, side) in children.zip(sides) {
                    self.env = side;
                    branches.push(self.type_of(&child));
                    match &mut ended {
                        Some(env) => env.join(&self.env),
                        None => ended = Some(self.env.clone()),
                    }
                }
                if let Some(ended) = ended {
                    self.env = ended;
                }
                Type::union(branches)
            }
            NodeKind::UNDEF_EXPR => Type::Undef,
            // A block inside an expression holds statements, and they are
            // walked as statements so that an `if` or a guard in it narrows
            // as it would anywhere else (NARROW-8d). A `do` block runs to its
            // end or leaves the sub, so what it leaves holds below it.
            NodeKind::DO_BLOCK_EXPR => {
                for child in node.children() {
                    if child.node_kind() == NodeKind::BLOCK {
                        self.block(&child);
                    } else {
                        self.expression(&child);
                    }
                }
                Type::Unknown
            }
            // Any other — `eval { ... }`, `try { ... }` — may stop partway
            // and come back, so below it is the join of what it left and
            // what there was before it.
            NodeKind::BLOCK => {
                let before = self.env.clone();
                self.block(node);
                self.env.join(&before);
                Type::Unknown
            }
            _ => {
                for child in node.children() {
                    self.expression(&child);
                }
                Type::Unknown
            }
        }
    }

    /// The list-context reading of an expression
    /// (`docs/return-inference.md`, "The list-context reading").
    ///
    /// Beside [`Pass::type_of`] rather than inside it: INFER-6a says every
    /// expression is typed in scalar context, and this is the second dispatch
    /// for the four places where the context is *written* rather than guessed
    /// — a list or array assignment, the elements of `[ ... ]`, a `foreach`
    /// header, and a `return`.
    ///
    /// Every arm walks its operands exactly once, because this is the walk and
    /// not a reading of one that already happened: a second pass over the same
    /// nodes would report every diagnostic in them twice, and over a nested
    /// list operator it would cost 2^depth.
    fn shape_of(&mut self, node: &SyntaxNode) -> ListShape {
        match node.node_kind() {
            // A bare `A, B`, and what a `(...)` holds.
            NodeKind::LIST_EXPR => {
                let elements: Vec<SyntaxNode> = node.children().collect();
                self.shape_of_elements(&elements)
            }
            NodeKind::PAREN_EXPR => {
                match ast::ParenExpr::cast(node.clone()).and_then(|view| view.inner()) {
                    Some(inner) => self.shape_of(&inner),
                    // `()` is a list of none, which is what makes `(Str)` a
                    // list of one.
                    None => ListShape::Fixed(Vec::new()),
                }
            }
            NodeKind::PREFIX_EXPR if ast::without_plus(node) != *node => {
                self.shape_of(&ast::without_plus(node))
            }
            // `@a` — its elements, when the array's element type is known.
            NodeKind::ARRAY_VAR => ListShape::of(element_of(&self.type_of(node))),
            // `$ref->@*` reads down to the element already.
            NodeKind::POSTFIX_DEREF_EXPR if is_plural(node) => {
                let ty = self.type_of(node);
                if has_hash_sigil(node) {
                    ListShape::Unknown
                } else {
                    ListShape::of(ty)
                }
            }
            // `@$ref` and `@{ ... }`, whose own scalar type nothing reads: it
            // is the *referent* that says what the elements are.
            NodeKind::DEREF_EXPR | NodeKind::BLOCK_DEREF_EXPR if is_plural(node) => {
                let inner = node.children().next().map(|inner| self.type_of(&inner));
                if has_hash_sigil(node) {
                    ListShape::Unknown
                } else {
                    ListShape::of(inner.map_or(Type::Unknown, |ty| element_of(&ty)))
                }
            }
            // A hash in list context is key/value pairs, and nothing
            // downstream wants them as a list.
            NodeKind::HASH_VAR => {
                let _ = self.type_of(node);
                ListShape::Unknown
            }
            NodeKind::TERNARY_EXPR => {
                if let Some(condition) = node.children().next() {
                    // `wantarray ? LIST : SCALAR` is the list branch, by
                    // definition of what it asked.
                    let asked = ast::Call::cast(condition.clone())
                        .and_then(|call| call.callee_name())
                        .is_some_and(|name| name == "wantarray");
                    self.expression(&condition);
                    let branches: Vec<SyntaxNode> = node.children().skip(1).collect();
                    let shapes: Vec<ListShape> = branches
                        .iter()
                        .map(|branch| self.shape_of(branch))
                        .collect();
                    if asked {
                        return shapes.into_iter().next().unwrap_or(ListShape::Unknown);
                    }
                    return join_shapes(shapes);
                }
                ListShape::Unknown
            }
            NodeKind::CALL_EXPR
            | NodeKind::LIST_CALL_EXPR
            | NodeKind::CODE_CALL_EXPR
            | NodeKind::BLOCK_CALL_EXPR
            | NodeKind::METHOD_CALL_EXPR => self.shape_of_call(node),
            // A literal, a reference, a `bless`, a subscript — one value, and
            // therefore a list of one.
            _ => ListShape::fixed(vec![self.type_of(node)]),
        }
    }

    /// `(A, B, ...)` — a slot per element.
    ///
    /// An element that is itself plural — `@x`, a call, a `map` — makes the
    /// whole thing an `Of`: nobody here counts how many there are, so nobody
    /// here knows which slot is which.
    fn shape_of_elements(&mut self, elements: &[SyntaxNode]) -> ListShape {
        if let [only] = elements {
            return self.shape_of(only);
        }
        let shapes: Vec<ListShape> = elements
            .iter()
            .map(|element| self.shape_of(element))
            .collect();
        concatenated(&shapes)
    }

    /// What a call gives back in list context.
    fn shape_of_call(&mut self, node: &SyntaxNode) -> ListShape {
        let name = ast::Call::cast(node.clone())
            .and_then(|call| call.callee_name())
            .or_else(|| {
                // `map { ... } @x` is a shape of its own and not an
                // `ast::Call`, so its callee is read off the node.
                (node.node_kind() == NodeKind::BLOCK_CALL_EXPR)
                    .then(|| {
                        node.children()
                            .find_map(ast::SubName::cast)
                            .map(|name| name.text())
                    })
                    .flatten()
            });
        match name.as_deref() {
            Some(operator @ ("map" | "grep" | "sort" | "reverse")) => {
                let operator = operator.to_string();
                return self.shape_of_operator(node, &operator);
            }
            // `keys` and `values` have a list-context answer the element
            // reading already knows (INFER-4c).
            Some("keys" | "values") => return ListShape::of(self.list_element(node)),
            _ => {}
        }
        let _ = self.type_of(node);
        match self.call_shape.take() {
            // The callee's own `list:` half. A callee that says nothing about
            // list context sinks this half and not the scalar one: a sub may
            // hand back one value in scalar context and a list in list
            // context, so its scalar type says nothing about its shape.
            Some((range, shape)) if range == node.text_range() => shape,
            _ => ListShape::Unknown,
        }
    }

    /// `map`, `grep`, `sort`, `reverse` — the operators whose list-context
    /// answer is their argument's rather than a callee's.
    ///
    /// `grep`, `sort` and `reverse` hand back some of what they were given, so
    /// the answer is their list widened to `Of`: how many come back is not
    /// something this pass counts. `map` hands back whatever its block said,
    /// which is readable when the block is one expression — and there `$_` is
    /// the element.
    fn shape_of_operator(&mut self, node: &SyntaxNode, name: &str) -> ListShape {
        let block = node
            .children()
            .find(|child| child.node_kind() == NodeKind::BLOCK);
        let mut operands: Vec<SyntaxNode> = node
            .children()
            .filter(|child| child.node_kind() == NodeKind::LIST_EXPR)
            .flat_map(|list| list.children().collect::<Vec<_>>())
            .collect();
        // `map EXPR, LIST` and `grep EXPR, LIST` put the expression at the
        // head of the same list as what it is applied to.
        let inline = (block.is_none() && matches!(name, "map" | "grep") && operands.len() > 1)
            .then(|| operands.remove(0));
        let source = self.shape_of_elements(&operands);
        let element = Type::union(source.members());

        let saved = self.env.clone();
        // `$_` is the element, which is the whole of what makes `map {
        // $_->name }` readable.
        self.env.bind(Sigil::Scalar, "_", element.clone());
        let mapped = match (&block, &inline) {
            (Some(block), _) => self.block_value(block),
            (None, Some(expression)) => Some(self.type_of(expression)),
            (None, None) => None,
        };
        // `grep` hands back the elements whose condition held, so the
        // condition is read as a narrowing of `$_` and what survives it is the
        // element type (`docs/types.md`, NARROW-7). `grep { $_ }` over an
        // `A | Undef` is an `A`, and so is `grep { defined $_ }`.
        let kept = (name == "grep").then(|| {
            let condition = match (&block, &inline) {
                (Some(block), _) => block_condition(block),
                (None, expression) => expression.clone(),
            };
            let Some(condition) = condition else {
                return element.clone();
            };
            let mut env = self.env.clone();
            narrowing(&env, &condition).apply_true(&mut env);
            env.get(Sigil::Scalar, "_")
        });
        self.env = saved;

        match name {
            "map" => ListShape::of(mapped.unwrap_or(Type::Unknown)),
            _ => ListShape::of(kept.unwrap_or(element)),
        }
    }

    /// The type of a block that is one expression statement, walking it
    /// either way.
    ///
    /// See [`block_condition`] for the same block read as a *condition*, which
    /// is what `grep` does with it.
    fn block_value(&mut self, block: &SyntaxNode) -> Option<Type> {
        let statements: Vec<SyntaxNode> = block.children().collect();
        let [only] = statements.as_slice() else {
            for statement in &statements {
                self.statement(statement);
            }
            return None;
        };
        if !matches!(
            only.node_kind(),
            NodeKind::EXPR_STMT | NodeKind::VAR_DECL_STMT
        ) {
            self.statement(only);
            return None;
        }
        let value = self.statement_parts(only);
        let modified = only
            .children()
            .any(|child| child.node_kind() == NodeKind::STMT_MODIFIER);
        // A modified statement falls through to its own condition, so what it
        // leaves is not the value it looks like.
        (!modified).then_some(value).flatten().map(|(_, ty)| ty)
    }

    fn anon_hash(&mut self, node: &SyntaxNode) -> Type {
        let view = ast::AnonHash::cast(node.clone()).expect("kind checked");
        let pairs = view.pairs();
        let mut slots = Vec::new();
        let mut values = Vec::new();
        let mut all_named = !pairs.is_empty();
        for pair in &pairs {
            let ty = self.type_of(pair.node());
            values.push(ty.clone());
            match pair.key() {
                Some(key) => slots.push((key.to_string(), ty)),
                None => all_named = false,
            }
        }
        if all_named {
            // A hash written with literal keys is a `Dict`, but a *slurpy*
            // one: nothing says the program will not put another key in it.
            Type::Dict {
                slots,
                slurpy: Some(Box::new(Type::Unknown)),
            }
        } else {
            Type::HashRef(Box::new(Type::union(values)))
        }
    }

    fn binary(&mut self, node: &SyntaxNode) -> Type {
        let view = ast::BinaryExpr::cast(node.clone()).expect("kind checked");
        let operator = view.operator();
        let left_node = view.left();
        let left = left_node.as_ref().map(|left| self.type_of(left));
        // perl short-circuits, so the right side is read under what the left
        // said: `$x && $x->foo` runs the call only where `$x` held, and `!$x
        // || $x->foo` only where it did not (`docs/types.md`, NARROW-6).
        // Matched before anything is read, because only these operators
        // narrow: the environment is cloned for them and not for the `+` of a
        // long left-associated chain.
        let holds = match operator {
            Some(TokenKind::LOGICAL_AND | TokenKind::AND_KW) => Some(true),
            Some(TokenKind::LOGICAL_OR | TokenKind::OR_KW | TokenKind::DEFINED_OR) => Some(false),
            _ => None,
        };
        let saved = holds.zip(left_node.as_ref()).map(|(holds, left_node)| {
            let facts = narrowing(&self.env, left_node);
            let saved = self.env.clone();
            if holds {
                facts.apply_true(&mut self.env);
            } else {
                facts.apply_false(&mut self.env);
            }
            saved
        });
        let right = view.right().map(|right| self.type_of(&right));
        if let Some(saved) = saved {
            self.env = saved;
        }
        match operator {
            Some(TokenKind::PLUS | TokenKind::MINUS | TokenKind::STAR) => {
                arithmetic(left.as_ref(), right.as_ref(), Arith::Widening)
            }
            // `%` truncates both sides before it divides, so it is an integer
            // whatever it was handed; `2 / 4` and `2 ** -1` are fractions, so
            // those two are `Num` however integral their operands are.
            Some(TokenKind::MODULO) => arithmetic(left.as_ref(), right.as_ref(), Arith::Integer),
            Some(TokenKind::SLASH | TokenKind::EXPONENT) => {
                arithmetic(left.as_ref(), right.as_ref(), Arith::Fractional)
            }
            Some(TokenKind::DOT | TokenKind::X_OP) => Type::Str,
            Some(
                TokenKind::EQ_EQ
                | TokenKind::NE
                | TokenKind::LT
                | TokenKind::GT
                | TokenKind::LE
                | TokenKind::GE
                | TokenKind::STR_EQ
                | TokenKind::STR_NE
                | TokenKind::STR_LT
                | TokenKind::STR_GT
                | TokenKind::STR_LE
                | TokenKind::STR_GE
                | TokenKind::ISA_KW,
            ) => Type::Bool,
            Some(TokenKind::SPACESHIP | TokenKind::STR_CMP) => Type::Int,
            // `$x // $default` and `$x || $default` leave the left's type
            // without its `undef`, joined with the right's.
            Some(TokenKind::DEFINED_OR | TokenKind::LOGICAL_OR | TokenKind::OR_KW) => {
                match (left, right) {
                    (Some(left), Some(right)) => Type::union(vec![left.without_undef(), right]),
                    _ => Type::Unknown,
                }
            }
            Some(TokenKind::LOGICAL_AND | TokenKind::AND_KW) => right.unwrap_or(Type::Unknown),
            _ => Type::Unknown,
        }
    }

    fn assignment(&mut self, node: &SyntaxNode) -> Type {
        let view = ast::Assign::cast(node.clone()).expect("kind checked");
        let Some(target) = view.target() else {
            return view
                .value()
                .map(|value| self.type_of(&value))
                .unwrap_or(Type::Unknown);
        };

        // `my ($self, %args) = @_` and `my $x = ...` share one path.
        let declaration = ast::VarDecl::cast(target.clone());
        let targets: Vec<Variable> = match &declaration {
            Some(declaration) => declaration.targets(),
            // Only a bare variable is a target whose type this records.
            // `$h->{k} = 1` assigns into `$h`, not to it — and a subscript on
            // the left is never a diagnostic anyway (autovivification).
            None => Variable::cast(target.clone()).into_iter().collect(),
        };
        let plural = targets.len() > 1 || declaration.as_ref().is_some_and(ast::VarDecl::is_list);

        // A left side written as a list, or as an array or a hash, *imposes*
        // list context: this is one of the places the context is written down
        // rather than guessed at (INFER-6a), so the value is read as a shape.
        let wants_list = plural || targets.iter().any(|one| one.sigil() != Sigil::Scalar);
        let (ty, shape) = match (view.value(), wants_list) {
            (Some(value), true) => {
                let shape = self.shape_of(&value);
                // In scalar context a list assignment is how many elements
                // were on the right, and nothing here reads that.
                (Type::Unknown, shape)
            }
            (Some(value), false) => {
                let ty = self.type_of(&value);
                // `my $count = @rows` is the count, which is what perl says
                // and what `scalar @rows` already answers here.
                let ty = if counts_elements(&value) {
                    Type::Int
                } else {
                    ty
                };
                (ty, ListShape::Unknown)
            }
            (None, _) => (Type::Unknown, ListShape::Unknown),
        };

        // `my $self = $class->new` carries the invocant marker into the
        // lexical, so that a `return $self` four lines later is still a
        // `Self` (`docs/types.md`, INFER-9b). Any other assignment takes it
        // away again, which is what makes a reassigned variable honest.
        let from_self = !wants_list
            && view.is_plain()
            && view.value().is_some_and(|value| {
                self.self_call == Some(value.text_range()) || self.is_invocant(&value)
            });

        if declaration.as_ref().and_then(ast::VarDecl::keyword) == Some(DeclKeyword::Local) {
            return ty;
        }
        // `my ($class, %args) = @_;` and `my $self = shift;` are the statements
        // the parameter list was *read from*
        // (`decl::params_from_arg_unpacking`), so the types are already bound
        // and this would only overwrite them with the `Unknown` that a list
        // assignment hands out. Which it did: every `$class` in the corpus was
        // `Unknown` by the time its `bless` asked.
        if view.value().is_some_and(|value| unpacks_arguments(&value)) {
            return ty;
        }

        for (index, variable) in targets.iter().enumerate() {
            let Some(name) = variable.name() else {
                continue;
            };
            let assigned = if wants_list {
                bound_from(&shape, variable.sigil(), index)
            } else if view.is_plain() {
                ty.clone()
            } else if view.operator() == Some(TokenKind::DOT_EQ) {
                // `$x .= EXPR` assigns a concatenation, which is a string
                // whatever either side held (`docs/types.md`, INFER-3d).
                // Unlike the substitutions below there is no caveat: the
                // operator always writes one back, even over a reference.
                Type::Str
            } else {
                // `$x //= ...` and friends combine rather than replace.
                Type::union(vec![self.env.get(variable.sigil(), &name), ty.clone()])
            };
            if let Type::InstanceOf(class) = &assigned {
                if self.program.has_destructor(class) {
                    self.guards.push(variable.syntax().text_range());
                }
            }
            // Without the cross-file returns, a call's value may be an object
            // held for its destructor that nobody here can name — `my $fh =
            // $self->open(...)` — and the quiet reading is that it is.
            if !wants_list
                && view.is_plain()
                && assigned == Type::Unknown
                && view
                    .value()
                    .is_some_and(|value| self.unanswered_calls.contains(&value.text_range()))
            {
                self.guards.push(variable.syntax().text_range());
            }
            self.env.bind(variable.sigil(), &name, assigned);
            self.note_self_var(&name, from_self);
        }
        // `my ($t, $err) = f()` over `(Thing, Undef) | (Undef, Err)` keeps
        // which alternative the two came from (`docs/types.md`, NARROW-10).
        if let ListShape::Either(alternatives) = &shape {
            let vars: Option<Vec<(Sigil, String)>> = targets
                .iter()
                .map(|variable| {
                    (variable.sigil() == Sigil::Scalar)
                        .then(|| variable.name().map(|name| (Sigil::Scalar, name)))
                        .flatten()
                })
                .collect();
            if let Some(vars) = vars.filter(|vars| vars.len() > 1) {
                let alternatives = alternatives
                    .iter()
                    .map(|alternative| {
                        (0..vars.len())
                            .map(|index| alternative.get(index).cloned().unwrap_or(Type::Undef))
                            .collect()
                    })
                    .collect();
                self.env.ties.push(Tie { vars, alternatives });
            }
        }
        if targets.is_empty() {
            // A subscript on the left is never a diagnostic
            // (autovivification), so it is walked but not read.
            self.expression(&target);
            // What it wrote over is no longer what a condition checked.
            if let Some(written) =
                ast::SubscriptChain::cast(target.clone()).and_then(|chain| Path::written_by(&chain))
            {
                self.env.forget(&written);
            }
        }
        ty
    }

    /// `$x =~ s/…/…/`, which leaves a string in `$x` (`docs/types.md`,
    /// INFER-3d).
    ///
    /// A substitution that fires assigns the rewritten string back, so the
    /// variable holds a `Str` from here on — the same reading an `$x .=
    /// EXPR` gets, and the one that types the `my $v = ...; $v =~ s/^ *//;
    /// $v` that half the corpus's string-shaping subs are written as.
    ///
    /// It is a reading rather than a guarantee. A substitution only assigns
    /// where it *fires*, so what it matched nothing against is still there —
    /// but a program that writes `s///` over `$x` is a program that means
    /// `$x` for a string, which is the same pragmatism INFER-2g takes with
    /// `Foo->new`.
    ///
    /// Where the variable was already known to be possibly `undef`, that
    /// half survives: `my $s; $s =~ s/abc/def/;` leaves `$s` **undef**,
    /// because the pattern found nothing to replace. The reading fills in
    /// what nothing was known about; it does not overrule what the program
    /// already said (`docs/types.md`, POLICY-2). `$x .= EXPR` has no such caveat — the
    /// concatenation is written back either way, so an undef `$x` comes out
    /// of it defined.
    ///
    /// The `/r` flag is the exception the flag exists for: it hands back the
    /// modified copy and leaves the variable alone.
    fn match_expression(&mut self, node: &SyntaxNode) -> Type {
        for child in node.children() {
            self.expression(&child);
        }
        if let Some(target) = substituted_target(node) {
            if let Some(name) = target.name() {
                let was = self.env.get(target.sigil(), &name);
                let now = if was.is_maybe() {
                    Type::maybe(Type::Str)
                } else {
                    Type::Str
                };
                self.env.bind(target.sigil(), &name, now);
            }
        }
        Type::Unknown
    }

    fn subscript(&mut self, node: &SyntaxNode) -> Type {
        let Some(chain) = ast::SubscriptChain::cast(node.clone()) else {
            for child in node.children() {
                self.expression(&child);
            }
            return Type::Unknown;
        };
        // `$h{k}` is an element of `%h` and `$a[0]` one of `@a` — the same
        // rule the scope pass holds to. Nothing tracks what a plain hash or
        // array holds, so such a step is `Unknown` and the chain starts over
        // from there.
        let steps = chain.steps();
        let direct = !arrowed(steps.first())
            && Variable::cast(chain.base().clone())
                .is_some_and(|variable| variable.sigil() == Sigil::Scalar);

        let mut current = if direct {
            Type::Unknown
        } else {
            self.type_of(chain.base())
        };
        let paths = Path::of_chain(&chain);
        for (index, step) in steps.iter().enumerate() {
            for inner in step.node().children().skip(1) {
                self.expression(&inner);
            }
            if direct && index == 0 {
                continue;
            }
            // What is being dereferenced is everything written before this
            // step: for `$h->{a}{b}` the second step's subject is `$h->{a}`,
            // which is the value that may be `undef` and the thing to guard.
            // A step's node spans the base and every step up to itself, so
            // the part before it is that node's first child.
            let subject = step
                .node()
                .children()
                .next()
                .map_or_else(|| source_of(node), |inner| source_of(&inner));
            // perl autovivifies an element read through something it can
            // assign to — a variable, or an element before it — so
            // `$u->{a}` with `$u` undef does not die; `f()->{a}` does,
            // since a call's value is nothing to vivify (`docs/types.md`,
            // INFER-5b).
            let vivifiable = match index {
                0 => Variable::cast(chain.base().clone()).is_some(),
                _ => matches!(
                    steps[index - 1],
                    ast::Step::Hash { .. } | ast::Step::Array { .. }
                ),
            };
            current = self.step(
                &current,
                step,
                step.node().text_range(),
                &subject,
                vivifiable,
            );
            // A condition that checked this very element (`docs/types.md`,
            // NARROW-9). `Defined` is all it says where nothing else is
            // known, and then the element's own type, less `undef`, says more.
            if let Some(narrowed) = paths[index]
                .as_ref()
                .and_then(|path| self.env.paths.get(path))
            {
                current = match narrowed {
                    Type::Defined => current.without_undef(),
                    other => other.clone(),
                };
            }
        }
        current
    }

    fn step(
        &mut self,
        base: &Type,
        step: &ast::Step,
        range: TextRange,
        subject: &str,
        vivifiable: bool,
    ) -> Type {
        if base.is_unknown() {
            return Type::Unknown;
        }
        let element = !matches!(step, ast::Step::Deref { .. });
        if element && vivifiable {
            // What was undef becomes an empty container, and the element
            // read from it is missing: the result may be `undef` too.
            if base.is_maybe() {
                return Type::maybe(self.element_step(&base.without_undef(), step, range));
            }
        } else {
            self.warn_maybe(base, range, subject);
        }
        self.element_step(&base.without_undef(), step, range)
    }

    /// What one step reads out of a base already known to be defined.
    fn element_step(&mut self, base: &Type, step: &ast::Step, range: TextRange) -> Type {
        let base = base.clone();
        match step {
            ast::Step::Hash { key, .. } => match (&base, key) {
                (Type::Dict { slots, slurpy }, Some(key)) => {
                    match slots.iter().find(|(name, _)| name == key) {
                        Some((_, ty)) => ty.required().clone(),
                        None if slurpy.is_none() => {
                            self.diagnostics.push(Diagnostic::new(
                                Code::UnknownKey,
                                range,
                                format!("`{key}` is not a key of `{base}`"),
                            ));
                            Type::Unknown
                        }
                        None => slurpy
                            .as_ref()
                            .map_or(Type::Unknown, |rest| element_of(rest)),
                    }
                }
                (Type::HashRef(value), _) => Type::maybe(value.as_ref().clone()),
                (Type::Map(_, value), _) => Type::maybe(value.as_ref().clone()),
                _ => Type::Unknown,
            },
            ast::Step::Array { index, .. } => match (&base, index) {
                (Type::Tuple(members), Some(index)) => usize::try_from(*index)
                    .ok()
                    .and_then(|index| members.get(index).cloned())
                    .unwrap_or(Type::Unknown),
                (Type::ArrayRef(element), _) => Type::maybe(element.as_ref().clone()),
                _ => Type::Unknown,
            },
            ast::Step::Deref { sigil, .. } => match (sigil, &base) {
                (Sigil::Array, Type::ArrayRef(element)) => element.as_ref().clone(),
                (Sigil::Hash, Type::HashRef(value)) => value.as_ref().clone(),
                (Sigil::Scalar, Type::ScalarRef(inner)) => inner.as_ref().clone(),
                _ => Type::Unknown,
            },
            ast::Step::Slice { .. } => Type::Unknown,
        }
    }

    /// The type of one value an expression contributes to a list literal.
    ///
    /// Every other type in this pass is a scalar-context one
    /// (`docs/types.md`, INFER-6a), and that is exactly what `keys` and
    /// `values` have no single answer to: `scalar keys %h` is a count and
    /// `[ keys %h ]` is the keys themselves. The elements of a `[ ... ]` are
    /// the one place where the context is written down rather than guessed
    /// at, so they are the one place that asks — this is not the list-context
    /// matching that `Returns:` still leaves alone (LIMIT-7).
    fn list_element(&mut self, node: &SyntaxNode) -> Type {
        let Some(call) = ast::Call::cast(node.clone()) else {
            return self.type_of(node);
        };
        let name = call.callee_name().unwrap_or_default();
        if !matches!(name.as_str(), "keys" | "values") {
            return self.type_of(node);
        }
        let arguments = operands(&call);
        let Some((first, rest)) = arguments.split_first() else {
            return Type::Unknown;
        };
        let hash = self.hash_argument(first);
        for extra in rest {
            self.expression(extra);
        }
        match (name.as_str(), hash) {
            ("keys", Type::Map(key, _)) => *key,
            ("keys", Type::HashRef(_) | Type::Dict { .. }) => Type::Str,
            ("values", Type::HashRef(value) | Type::Map(_, value)) => *value,
            ("values", Type::Dict { slots, slurpy }) => {
                let mut members: Vec<Type> = slots.into_iter().map(|(_, ty)| ty).collect();
                // A slurpy `Dict` says the other keys hold something too, and
                // what that is joins what the named ones hold.
                if let Some(rest) = slurpy {
                    members.push(*rest);
                }
                Type::union(members)
            }
            _ => Type::Unknown,
        }
    }

    /// The hash a `keys` or `values` was handed, as the type of a reference
    /// to it.
    ///
    /// `%$h` and `%{ ... }` are the hash a reference points at, so what is
    /// wanted is the referent's type. `$h->%*` is the same hash written the
    /// other way, and the subscript pass already reads it — down to its
    /// *element*, which is put back into a `HashRef` here so that one match
    /// answers all three. A bare `%h` is a hash whose element type this pass
    /// does not track (INFER-5a), and everything else is `Unknown`.
    fn hash_argument(&mut self, node: &SyntaxNode) -> Type {
        let hash_sigil = ast::tokens(node).any(|token| token.token_kind() == TokenKind::HASH_SIGIL);
        match node.node_kind() {
            NodeKind::DEREF_EXPR | NodeKind::BLOCK_DEREF_EXPR if hash_sigil => {
                match node.children().next() {
                    Some(inner) => self.type_of(&inner),
                    None => Type::Unknown,
                }
            }
            NodeKind::POSTFIX_DEREF_EXPR if hash_sigil => {
                Type::HashRef(Box::new(self.type_of(node)))
            }
            _ => {
                self.expression(node);
                Type::Unknown
            }
        }
    }

    fn call(&mut self, node: &SyntaxNode) -> Type {
        let call = ast::Call::cast(node.clone()).expect("kind checked");
        let name = call.callee_name();
        let arguments = match name.as_deref() {
            Some("return") => returned_values(&call),
            _ => call.args(),
        };
        let typed = self.type_all(&arguments);
        let Some(name) = name else {
            return Type::Unknown;
        };
        // What these change under a container is no longer what a condition
        // checked: `delete $h->{k}`, and the operators that move an array's
        // elements to other indices.
        if matches!(
            name.as_str(),
            "delete" | "shift" | "pop" | "splice" | "unshift" | "push" | "undef"
        ) {
            if let Some(operand) = operands(&call).first() {
                self.forget_under(operand);
            }
        }
        if name == "return" {
            self.check_return(&typed, call.callee_range());
            if self.inference.is_some() {
                self.return_site(&typed);
            }
            return Type::Unknown;
        }
        // `goto &other` hands the whole call over, arguments included, so
        // what the caller receives is what `other` returns.
        if name == "goto" {
            self.goto_site(&arguments, node);
        }
        if name == "bless" {
            let ty = self.bless(&typed);
            // One object, in either context.
            self.one_value(node, &ty);
            return ty;
        }
        // `scalar @a` is a count and `scalar $obj->rows` is whatever `rows`
        // gives back in scalar context — which is what every type in this
        // pass already is. Saying `Int` for both was how `scalar $sth->bind`
        // became an `Int` that then failed to be an `ArrayRef`.
        if name == "scalar" {
            let operands = operands(&call);
            let Some(operand) = operands.first() else {
                return Type::Unknown;
            };
            let ty = self.typed_or_walk(&typed, operand);
            let ty = if counts_elements(operand) {
                Type::Int
            } else {
                ty
            };
            // `scalar` is the operator that says "one value" out loud.
            self.one_value(node, &ty);
            return ty;
        }
        if let Some(builtin) = builtin_return(&name) {
            // The ones with a type hand back one value; the ones this answers
            // `Unknown` for are the list operators, whose shape is read off
            // their arguments instead (`Pass::shape_of_operator`).
            if !builtin.is_unknown() {
                self.one_value(node, &builtin);
            }
            return builtin;
        }
        let offset = u32::from(node.text_range().start());
        let Some(symbol) = self.program.resolve_call(self.file, offset, &name) else {
            return Type::Unknown;
        };
        let params = symbol.params.clone();
        let returns = symbol.returns.clone();
        self.note_unanswered(node, &returns);
        self.check_arguments(&params, &call.pairs(), &typed, &name, call.callee_range());
        self.call_shape = Some((node.text_range(), returns.list));
        returns.scalar
    }

    /// The argument count of a method call, against what `name` declares.
    fn check_method_arity(
        &mut self,
        params: &Params,
        call: &ast::MethodCall,
        arguments: &[SyntaxNode],
        name: &str,
    ) {
        let shape = crate::arity::CallShape::of(arguments, &call.pairs());
        crate::arity::check_shape(
            params,
            &shape,
            true,
            name,
            call.method_range(),
            &mut self.diagnostics,
        );
    }

    fn method_call(&mut self, node: &SyntaxNode) -> Type {
        let call = ast::MethodCall::cast(node.clone()).expect("kind checked");
        let arguments = call.args();
        let typed = self.type_all(&arguments);
        let Some(invocant) = call.invocant() else {
            return Type::Unknown;
        };
        let Some(method) = call.method_name() else {
            // `$obj->$name(...)` is opaque (`docs/typecheck.md`, non-goals).
            return Type::Unknown;
        };

        // A bareword invocant is a class; a value's class comes from its type.
        let bareword = bareword_class(&invocant);
        // Whether the class is one a *value* was said to be an instance of,
        // rather than one the call names. `URI->host` asks about the package
        // `URI`; `$u->host` asks about whatever `$u` holds, and the annotation
        // that said `URI` is only as good as `URI::new` was
        // ([`Program::hands_back_another_class`]).
        let mut on_an_instance = false;
        let class = match bareword {
            Some(class) => Some(class),
            None => {
                let ty = self.type_of(&invocant);
                self.warn_maybe(&ty, call.method_range(), &source_of(&invocant));
                match ty.without_undef() {
                    Type::InstanceOf(class) => {
                        on_an_instance = true;
                        Some(class)
                    }
                    // `$class->m` in a class method: `$class` is this package
                    // or a subclass, and a method the package declares is one
                    // every subclass has too (`docs/types.md`, INFER-9a).
                    Type::ClassName(Some(class)) => Some(class),
                    _ => None,
                }
            }
        };
        let Some(class) = class else {
            return Type::Unknown;
        };
        // Whether this call is `$class->...` / `$self->...` on the sub's own
        // invocant, which is what makes its value a `Self` below.
        let on_invocant = self.is_invocant(&invocant);
        let receiver = class.clone();
        if let Some(table) = &mut self.record {
            table.methods.push(MethodSite {
                receiver: invocant.text_range(),
                method_range: call.method_range(),
                class: class.clone(),
                method: method.clone(),
                from: self.package.clone(),
            });
        }

        let result = match self
            .program
            .resolve_method_from(&class, &method, &self.package)
        {
            MethodLookup::Found(MethodKind::Sub(symbol)) => {
                let params = symbol.params.clone();
                let returns = symbol.returns.clone();
                self.note_unanswered(node, &returns);
                // The count as well as the types: the arity pass counts
                // function calls and leaves every method to this one, which
                // is where method resolution is.
                self.check_method_arity(&params, &call, &arguments, &symbol.name);
                self.check_arguments(&params, &call.pairs(), &typed, &method, call.method_range());
                // `Foo->new(...)` is an `InstanceOf['Foo']` (`docs/typecheck.md`,
                // "Inference"). Only where the run actually read a `sub new`,
                // so a class it never saw stays `Unknown`; a `Returns:` wins
                // over it; a framework's generated constructor never reaches
                // here; and the body has to say the value is one of the class
                // (INFER-2g), because `URI->new` hands back a `URI::http`.
                if returns.scalar.is_unknown() && method == "new" && symbol.constructs_own_class {
                    // Answered by the constructor rule rather than by the
                    // body, which makes it one object in either context.
                    let ty = Type::InstanceOf(class);
                    self.one_value(node, &ty);
                    ty
                } else if returns.invocant {
                    // A sub that returns its invocant returns the class it
                    // was *called* on: `Child->new->set_x(1)->extra` is a
                    // `Child` walking through `Base::set_x`
                    // (`docs/return-inference.md`, "`$self` comes back as the
                    // caller's class"). The marker is in both halves.
                    let package = symbol.package.clone();
                    self.call_shape = Some((
                        node.text_range(),
                        shape_with_invocant(&returns.list, &package, &class),
                    ));
                    with_invocant(&returns.scalar, &package, &class)
                } else {
                    self.call_shape = Some((node.text_range(), returns.list));
                    returns.scalar
                }
            }
            // An attribute's methods are callables like any other: what
            // `$obj->set_count(...)` may be passed is what the slot was
            // declared, and how many arguments it takes is the framework's
            // shape (`docs/types.md`, METHOD-4c). Read as a type and nothing
            // else, none of that was ever compared.
            MethodLookup::Found(MethodKind::Attribute(attribute)) => {
                let params = attribute.params(&method);
                let returns = self.program.slot_type(&class, attribute, &method);
                self.check_method_arity(&params, &call, &arguments, &method);
                self.check_arguments(&params, &call.pairs(), &typed, &method, call.method_range());
                // An accessor hands back one value, whatever the context.
                self.one_value(node, &returns);
                returns
            }
            MethodLookup::Found(MethodKind::Constructor) => {
                self.check_constructor(&class, &call.pairs(), &typed, call.method_range());
                let ty = Type::InstanceOf(class);
                self.one_value(node, &ty);
                ty
            }
            MethodLookup::Found(MethodKind::Universal) | MethodLookup::Unknown => Type::Unknown,
            MethodLookup::Missing => {
                // Name what was actually searched: `SUPER::` looked above the
                // package holding the line, and `A::b` looked in `A`.
                let message = match method.rsplit_once("::") {
                    Some(("SUPER", bare)) => {
                        format!("no parent of `{}` declares a method `{bare}`", self.package)
                    }
                    Some((qualified, bare)) => {
                        format!("`{qualified}` declares no method `{bare}`")
                    }
                    None => format!("`{class}` declares no method `{method}`"),
                };
                // Louder where nothing could have been missed: every module
                // the class and its ancestors `use` was read, *and* the class
                // is one whose own `new` hands back one of it — so "declares
                // no method" is about a closed world, and about the world the
                // value is actually in (`docs/types.md`, DIAG-7a).
                let diagnostic = Diagnostic::new(Code::UnknownMethod, call.method_range(), message);
                let closed = self.program.closed_world(&class)
                    && !(on_an_instance && self.program.hands_back_another_class(&class));
                self.diagnostics.push(if closed {
                    diagnostic.at(Severity::Warning)
                } else {
                    diagnostic
                });
                Type::Unknown
            }
        };
        // `Self`, the constructor half of the invocant rule: a value built
        // *from* the invocant — `$class->new`, `$self->clone` — is of the
        // class the caller named, not of the package the code was written in
        // (`docs/types.md`, INFER-9b). The value's own class is the test, so
        // `$class->config` handing back a `Config` is not one of these.
        if on_invocant && holds_own_class(&result, &receiver) {
            self.self_call = Some(node.text_range());
        }
        result
    }

    /// `bless $self, $class` — the value's class, and the variable's from here on.
    ///
    /// The second half is what makes a constructor that borrows a parent's
    /// readable: `XML::Twig::new` writes `$self = XML::Parser->new(%args)` and
    /// then blesses `$self` into its own class four lines later, and without
    /// the re-bless every method called on it afterwards is looked up on
    /// `XML::Parser`.
    fn bless(&mut self, typed: &Typed) -> Type {
        let class = typed
            .nodes
            .get(1)
            .map_or(Type::Unknown, |node| self.class_named(node, &typed.nth(1)));
        // A `bless` always changes what its first argument is. Where the
        // class cannot be read, the honest answer is that nobody knows what
        // the value is now — not that it is still whatever it was before.
        if let Some(variable) = typed.nodes.first().cloned().and_then(Variable::cast) {
            if let Some(name) = variable.name() {
                self.env.bind(variable.sigil(), &name, class.clone());
            }
        }
        class
    }

    /// What class an expression in `bless`'s second slot names.
    ///
    /// A literal names itself; `__PACKAGE__` and a `ClassName` — which is what
    /// a sub's `$class` invocant is bound to — name the package the `bless` is
    /// written in, since that is what `Package->new` passes. `ref($proto) ||
    /// $proto` reaches here as a union holding a `ClassName` and is read the
    /// same way; a subclass calling it inherits the answer, which is the
    /// assumption every `$self` in the file is already bound under.
    fn class_named(&mut self, node: &SyntaxNode, ty: &Type) -> Type {
        if let Some(text) = ast::key_text(node) {
            if text == "__PACKAGE__" {
                return Type::InstanceOf(self.package.clone());
            }
            if looks_like_a_package(&text) {
                return Type::InstanceOf(text);
            }
            return Type::Unknown;
        }
        match class_of(ty) {
            Some(class) => Type::InstanceOf(class),
            None if names_a_class(ty) => Type::InstanceOf(self.package.clone()),
            None => Type::Unknown,
        }
    }

    /// One `return`, as the site table reads it
    /// (`docs/return-inference.md`, "Sites").
    fn return_site(&mut self, typed: &Typed) {
        let (ty, invocant) = match typed.nodes {
            // `return;` is `undef` in scalar context, and never `Returns: ()`
            // — "returns nothing, do not use the value" is a statement about
            // intent that only an annotation can make.
            [] => (Type::Undef, false),
            [only] => self.read_site(only, typed.nth(0)),
            // `return $a, $b` is a list, whose scalar reading nobody wants.
            _ => (Type::Unknown, false),
        };
        // The scalar reading first, so that a site the invocant marker
        // answered is one value of *that* type in list context too.
        let shape = self.return_shape(typed, &ty);
        if let Some(inference) = &mut self.inference {
            inference.sites.push(ty, shape, invocant);
        }
    }

    /// `goto &NAME`, whose answer is `NAME`'s
    /// (`docs/return-inference.md`, "A `goto` is a tail call").
    ///
    /// A tail call in the strict sense: perl replaces this sub's frame with
    /// the target's, `@_` and all, and the value the caller receives is the
    /// target's. So it is a site, of exactly the type a `return NAME(@_)`
    /// in its place would have been.
    ///
    /// Only the `&BAREWORD` spelling names a sub. `goto &$code`, `goto
    /// &{$x}` and `goto $code` name one nobody here read, and `goto LABEL`
    /// is not a call at all — those stay opaque. The invocant marker is not carried across: `@_` reaches
    /// the target as it stands *now*, which a `shift` above may already have
    /// taken the invocant off.
    fn goto_site(&mut self, arguments: &[SyntaxNode], node: &SyntaxNode) {
        if self.inference.is_none() {
            return;
        }
        let offset = u32::from(node.text_range().start());
        let target = match arguments {
            [only] => goto_target(only),
            _ => None,
        }
        .and_then(|name| self.program.resolve_call(self.file, offset, &name))
        .map(|symbol| symbol.returns.clone());
        let Some(inference) = &mut self.inference else {
            return;
        };
        match target {
            Some(returns) => inference.sites.push(returns.scalar, returns.list, false),
            None => inference.sites.opaque = true,
        }
    }

    /// The list half of one `return`.
    fn return_shape(&mut self, typed: &Typed, scalar: &Type) -> ListShape {
        match typed.nodes {
            // `return;` hands back an empty list, which is a length rather
            // than an absence: `my ($x) = f()` off it binds `undef`.
            [] => ListShape::Fixed(Vec::new()),
            [only] => {
                // `wantarray ? LIST : SCALAR` is the *list* branch here, the
                // mirror of what the scalar half took.
                match wantarray_branches(only) {
                    Some((list, _)) => self.shape_of(&list),
                    None => self.shape_site(only, scalar.clone()),
                }
            }
            nodes => {
                let shapes: Vec<ListShape> = nodes
                    .iter()
                    .enumerate()
                    .map(|(index, node)| self.shape_site(node, typed.nth(index)))
                    .collect();
                concatenated(&shapes)
            }
        }
    }

    /// Note that the call just typed hands back exactly one value, so its
    /// list-context answer is a list of one.
    ///
    /// Said where the *rule* decided the answer rather than where a callee's
    /// `Returns:` did: a sub with a scalar type and no written shape says
    /// nothing about list context (INFER-6b), but a generated constructor, an
    /// accessor and `bless` are each one value by construction.
    fn one_value(&mut self, node: &SyntaxNode, ty: &Type) {
        self.call_shape = Some((node.text_range(), ListShape::fixed(vec![ty.clone()])));
    }

    /// The list shape of a value the walk has already been over, without
    /// walking it a second time where the first walk answered.
    ///
    /// `type_all` has been over this node. A node that is one value is a list
    /// of one and needs nothing more; a call left its list half in the side
    /// channel; and only the rest — a literal list, an array, a `map` — is
    /// read again, which is one walk of that expression rather than of
    /// everything under it.
    fn shape_site(&mut self, node: &SyntaxNode, ty: Type) -> ListShape {
        if let Some((range, shape)) = self.call_shape.clone() {
            if range == node.text_range() {
                return shape;
            }
        }
        match node.node_kind() {
            // One child, and the same type: `return $self->{name}` arrives
            // wrapped in a `LIST_EXPR` and is not a list.
            NodeKind::LIST_EXPR => match sole_child(node) {
                Some(only) => self.shape_site(&only, ty),
                None => ListShape::Fixed(Vec::new()),
            },
            NodeKind::PAREN_EXPR => {
                match ast::ParenExpr::cast(node.clone()).and_then(|view| view.inner()) {
                    Some(inner) => self.shape_site(&inner, ty),
                    None => ListShape::Fixed(Vec::new()),
                }
            }
            // A call the side channel did not answer: either the run could
            // not resolve it, or it is one of the operators whose answer is
            // its argument's.
            NodeKind::CALL_EXPR
            | NodeKind::LIST_CALL_EXPR
            | NodeKind::CODE_CALL_EXPR
            | NodeKind::BLOCK_CALL_EXPR
            | NodeKind::METHOD_CALL_EXPR => {
                if reads_its_list(node) {
                    self.shape_of(node)
                } else {
                    ListShape::Unknown
                }
            }
            NodeKind::TERNARY_EXPR
            | NodeKind::ARRAY_VAR
            | NodeKind::HASH_VAR
            | NodeKind::DEREF_EXPR
            | NodeKind::BLOCK_DEREF_EXPR
            | NodeKind::POSTFIX_DEREF_EXPR => self.shape_of(node),
            // Anything else is one value, and therefore a list of one.
            _ => ListShape::fixed(vec![ty]),
        }
    }

    /// The scalar type of one value handed back, and whether it is the
    /// invocant.
    fn read_site(&mut self, node: &SyntaxNode, ty: Type) -> (Type, bool) {
        // `wantarray ? LIST : SCALAR` hands back the scalar branch, by
        // definition of what it asked — whatever the list branch holds, which
        // is the half a list-context reading takes.
        if let Some((_, branch)) = wantarray_branches(node) {
            if is_plural(&branch) {
                return (Type::Unknown, false);
            }
            let ty = self.type_of(&branch);
            return (ty, false);
        }
        // A list's scalar reading is a count, and only because it is: saying
        // `Int` would invite `my $rows = $self->rows` off a `return @rows` to
        // be typed as one — a bug the checker should stay quiet about rather
        // than certify.
        if is_plural(node) {
            return (Type::Unknown, false);
        }
        if self.is_invocant(node) {
            // `$_[0]` is bound to nothing, so the marker is also what says
            // what the value is.
            if ty.is_unknown() {
                return (Type::InstanceOf(self.package.clone()), true);
            }
            return (ty, true);
        }
        // Not the invocant itself but a value built from it: `sub build { my
        // $class = shift; return $class->new }` hands a `Child` back to
        // `Child->build`, which is the whole point of writing `$class->new`
        // rather than `Base->new`.
        if self.self_call == Some(node.text_range()) || self.holds_self(node) {
            return (ty, true);
        }
        (ty, false)
    }

    /// Whether an expression is a lexical [`Pass::note_self_var`] marked.
    fn holds_self(&self, node: &SyntaxNode) -> bool {
        let Some(inference) = &self.inference else {
            return false;
        };
        if node.node_kind() != NodeKind::SCALAR_VAR {
            return false;
        }
        Variable::cast(node.clone())
            .and_then(|variable| variable.name())
            .is_some_and(|name| inference.self_vars.contains(&name))
    }

    /// Whether an expression hands back the invocant itself.
    ///
    /// The invocant, or a choice between it and something else: `return $ok ?
    /// $self : undef` is a `Maybe` whose `InstanceOf` is still the caller's
    /// class. Nothing deeper than that — `$self->{parent}` mentions `$self`
    /// and is not it.
    fn is_invocant(&self, node: &SyntaxNode) -> bool {
        let Some(inference) = &self.inference else {
            return false;
        };
        if inference.invocant == Invocant::None {
            return false;
        }
        match node.node_kind() {
            NodeKind::SCALAR_VAR => match &inference.invocant {
                Invocant::Named(name) => {
                    Variable::cast(node.clone())
                        .and_then(|view| view.name())
                        .as_deref()
                        == Some(name.as_str())
                }
                _ => false,
            },
            NodeKind::ARRAY_SUBSCRIPT_EXPR => {
                inference.invocant == Invocant::Implicit && is_first_argument(node)
            }
            NodeKind::PAREN_EXPR | NodeKind::LIST_EXPR => match sole_child(node) {
                Some(only) => self.is_invocant(&only),
                None => false,
            },
            NodeKind::TERNARY_EXPR => node
                .children()
                .skip(1)
                .any(|branch| self.is_invocant(&branch)),
            // `bless {...}, $class` is the invocant written the other way
            // round: a class method blesses into the class it was called on,
            // so what comes back is one of *that* class and not one of the
            // package the `bless` is written in.
            NodeKind::CALL_EXPR | NodeKind::LIST_CALL_EXPR => {
                let Some(call) = ast::Call::cast(node.clone()) else {
                    return false;
                };
                call.callee_name().as_deref() == Some("bless")
                    && call
                        .args()
                        .get(1)
                        .is_some_and(|class| self.is_invocant(class))
            }
            _ => false,
        }
    }

    /// A `return` against the sub's `Returns:`.
    ///
    /// The annotation wins and the inferred shape is checked against it
    /// (`docs/typecheck.md`, "`Returns:`"): a `return "x"` in a sub declared
    /// `Returns: Int` is a diagnostic at the `return`.
    ///
    /// Always a `warning`, however plainly both sides are written down
    /// (`docs/types.md`, ANNOT-7a). The other side here is a *comment*, which
    /// perl does not enforce and which the body may simply have outgrown; the
    /// code is what runs, so this says the two disagree without deciding
    /// which of them is wrong.
    fn check_return(&mut self, typed: &Typed, at: TextRange) {
        // Only ever against a written annotation (`docs/types.md`, ANNOT-7a).
        // A type read off this very body has nothing to contradict: it is the
        // join of these sites, so every one of them agrees with it by
        // construction, and asking would be the walk checking its own
        // arithmetic.
        if self.returns.inferred {
            return;
        }
        if self.returns.list == ListShape::Nothing {
            if let Some(first) = typed.nodes.first() {
                self.diagnostics.push(Diagnostic::new(
                    Code::ReturnMismatch,
                    first.text_range(),
                    "this sub is declared `Returns: ()` and returns a value".to_string(),
                ));
            }
            return;
        }
        self.check_returned_shape(typed, at);
        let declared = self.returns.scalar.clone();
        if declared.is_unknown() || matches!(declared, Type::Any) {
            return;
        }
        // Only a single value has a shape to compare: `return ($a, $b)` is a
        // list, and the list half of `Returns:` is what would speak to it.
        let [only] = typed.nodes else {
            return;
        };
        let value = typed.nth(0);
        if value.is_unknown() || compatible(&value, &declared, self.program) {
            return;
        }
        self.diagnostics.push(
            Diagnostic::new(
                Code::ReturnMismatch,
                only.text_range(),
                format!(
                    "`{}` (`{value}`) returned from a sub declared `Returns: {declared}`",
                    source_of(only)
                ),
            )
            .about(source_of(only)),
        );
    }

    /// The list half of a `return` against the list half of the annotation
    /// (`docs/return-inference.md`, "What it checks").
    ///
    /// The other half of ANNOT-7a, and the reason `Returns: (A, B)` was worth
    /// a notation: a length that does not agree — the annotation says two and
    /// the `return` has three of them — is reported beside a slot whose type
    /// does not agree, both at the severity the scalar half uses.
    fn check_returned_shape(&mut self, typed: &Typed, at: TextRange) {
        let declared = self.returns.list.clone();
        let found = self.returned_shape(typed);
        // An alternation is satisfied by *any* of its alternatives, which is
        // the whole reason they are kept apart: `return (undef, $err)` is not
        // a `(Value, Undef)` and does not have to be.
        if let ListShape::Either(shapes) = &declared {
            self.check_returned_alternation(shapes, &declared, &found, typed, at);
            return;
        }
        let (ListShape::Fixed(_) | ListShape::Of(_)) = declared else {
            return;
        };
        match (&declared, &found) {
            (ListShape::Fixed(want), ListShape::Fixed(have)) if want.len() != have.len() => {
                let range = typed.nodes.first().map_or(at, |node| node.text_range());
                self.report_returned_width(range, have.len(), &declared, want.len());
            }
            (ListShape::Fixed(want), ListShape::Fixed(have)) => {
                for (index, (slot, value)) in want.iter().zip(have).enumerate() {
                    let Some(node) = typed.nodes.get(index) else {
                        continue;
                    };
                    self.check_returned_slot(value, slot, node);
                }
            }
            // A length nobody counted, so only the elements are left to
            // compare — which is what `return @rows` against `(Row ...)` is.
            (ListShape::Of(slot), have) => {
                let slot = slot.clone();
                for (index, value) in have.members().iter().enumerate() {
                    let node = typed.nodes.get(index).or_else(|| typed.nodes.first());
                    let Some(node) = node else { continue };
                    self.check_returned_slot(value, &slot, node);
                }
            }
            (ListShape::Fixed(_), _) => {}
            _ => {}
        }
    }

    /// A `return` against an alternation: it fits when it fits any one
    /// alternative.
    ///
    /// The length is still written down on both sides, so a `return` of the
    /// wrong width is reported the way a single shape reports it. What is
    /// *not* reported is a slot that disagrees with one alternative, because
    /// the other one is what it was written for.
    fn check_returned_alternation(
        &mut self,
        shapes: &[Vec<Type>],
        declared: &ListShape,
        found: &ListShape,
        typed: &Typed,
        at: TextRange,
    ) {
        let ListShape::Fixed(have) = found else {
            return;
        };
        let want = declared.slots().map_or(0, |slots| slots.len());
        let range = typed.nodes.first().map_or(at, |node| node.text_range());
        if want != have.len() {
            self.report_returned_width(range, have.len(), declared, want);
            return;
        }
        let fits = shapes.iter().any(|want| {
            want.iter().zip(have).all(|(slot, value)| {
                value.is_unknown() || slot.is_unknown() || compatible(value, slot, self.program)
            })
        });
        if fits {
            return;
        }
        let written = ListShape::Fixed(have.clone()).written().unwrap_or_default();
        self.diagnostics.push(Diagnostic::new(
            Code::ReturnMismatch,
            range,
            format!(
                "`{written}` returned, which is none of the shapes `Returns: {}` names",
                declared.written().unwrap_or_default()
            ),
        ));
    }

    /// A `return` of `have` values where the annotation names `want`.
    fn report_returned_width(
        &mut self,
        range: TextRange,
        have: usize,
        declared: &ListShape,
        want: usize,
    ) {
        self.diagnostics.push(Diagnostic::new(
            Code::ReturnMismatch,
            range,
            format!(
                "this `return` hands back {have} value{} where `Returns: {}` names {want}",
                if have == 1 { "" } else { "s" },
                declared.written().unwrap_or_default(),
            ),
        ));
    }

    /// One slot of a returned list against the slot the annotation named.
    fn check_returned_slot(&mut self, value: &Type, slot: &Type, node: &SyntaxNode) {
        if value.is_unknown() || slot.is_unknown() || compatible(value, slot, self.program) {
            return;
        }
        self.diagnostics.push(Diagnostic::new(
            Code::ReturnMismatch,
            node.text_range(),
            format!(
                "`{value}` returned where `Returns: {}` names `{slot}`",
                self.returns.list.written().unwrap_or_default()
            ),
        ));
    }

    /// The shape of a `return`, as far as its arguments alone say.
    ///
    /// It walks nothing. The checking pass *is* the walk, so reading the
    /// return a second time would report everything inside it twice — and
    /// over a nested list operator it would cost 2^depth. So this reads the
    /// types the walk already produced, and where they do not say — a call, a
    /// nested list — the answer is `Unknown`, which is silent.
    fn returned_shape(&self, typed: &Typed) -> ListShape {
        // `return @rows` against `(Row ...)`: checked by element, which the
        // array's own type already says.
        if let [only] = typed.nodes {
            if only.node_kind() == NodeKind::ARRAY_VAR {
                return ListShape::of(element_of(&typed.nth(0)));
            }
        }
        let mut slots = Vec::new();
        for (index, node) in typed.nodes.iter().enumerate() {
            if is_plural(node) || is_a_call(node) {
                return ListShape::Unknown;
            }
            slots.push(typed.nth(index));
        }
        ListShape::fixed(slots)
    }

    /// A `Foo->new(key => value)` against the attributes `Foo` declares.
    fn check_constructor(
        &mut self,
        class: &str,
        pairs: &[ast::Arg],
        typed: &Typed,
        range: TextRange,
    ) {
        if self
            .program
            .facts(class)
            .iter()
            .any(|facts| facts.buildargs)
            || self.program.has_unknown_ancestor(class)
        {
            // `BUILDARGS` rewrites what it was given before anything sees it.
            return;
        }
        // The `Class::Accessor::Lite` constructor blesses the hash it was
        // handed rather than checking it, so a key with no accessor behind it
        // is still readable as `$self->{key}` and the program may well be
        // right. Worth saying, at one severity below the contradiction it
        // would be against a constructor that rejects the key.
        let open = self
            .program
            .facts(class)
            .iter()
            .any(|facts| facts.open_constructor);
        let attributes = self.program.attributes(class);
        if attributes.is_empty() {
            return;
        }
        let Some(given) = self.check_named(
            pairs,
            typed,
            |key| {
                let attribute = attributes.iter().find(|attribute| attribute.name == key)?;
                Some(NamedSlot {
                    ty: attribute.ty.clone(),
                    what: format!("`{key}`"),
                    undef_ok: false,
                })
            },
            // A constructor that may take more than it declares is the
            // inferred side.
            |key, range| {
                Diagnostic::new(
                    Code::UnknownKey,
                    range,
                    format!("`{class}` declares no attribute `{key}`"),
                )
                .inferred_unless(!open)
            },
        ) else {
            return;
        };
        // An open constructor requires nothing: it never looks at what it was
        // given, so there is nothing it can find missing.
        if open {
            return;
        }
        // A name is required only when *every* declaration of it says so.
        // `has '+name' => (default => 'x')` restates an inherited attribute to
        // fill it in, so the parent's `required => 1` is no longer the last
        // word on it. The `+` is gone by now: it is part of the spelling, not
        // of the name, and the recogniser drops it.
        let mut missing: Vec<&str> = Vec::new();
        for attribute in &attributes {
            let name = attribute.name.as_str();
            if given.contains(&name) || missing.contains(&name) {
                continue;
            }
            let filled = attributes
                .iter()
                .any(|other| other.name == name && (other.defaulted || !other.required));
            if !filled {
                missing.push(name);
            }
        }
        self.report_missing(&missing, range, &format!("`{class}`"));
    }

    /// Each `key => value` of a call against the slot `slot` finds for its
    /// key, and a key with no slot reported as `unknown` says. The keys the
    /// call gave, or `None` when one is not written down: an argument list
    /// with a computed key is not one this can count.
    ///
    /// A constructor's attributes and a sub's named parameters are checked the
    /// same way, and differ only in what a slot is and how a stray key is
    /// worded.
    fn check_named<'pairs>(
        &mut self,
        pairs: &'pairs [ast::Arg],
        typed: &Typed,
        slot: impl Fn(&str) -> Option<NamedSlot>,
        unknown: impl Fn(&str, TextRange) -> Diagnostic,
    ) -> Option<Vec<&'pairs str>> {
        let mut given = Vec::new();
        for pair in pairs {
            let key = pair.key()?;
            given.push(key);
            let Some(slot) = slot(key) else {
                self.diagnostics.push(unknown(key, pair.range()));
                continue;
            };
            let value = self.typed_or_walk(typed, pair.node());
            if slot.undef_ok && value == Type::Undef {
                continue;
            }
            self.check_value(&value, &slot.ty, pair.node(), &slot.what);
        }
        Some(given)
    }

    /// The names a call had to pass and did not (`docs/types.md`, DIAG-13).
    ///
    /// Reported once, against the call, rather than once per name: what the
    /// reader has to fix is the argument list, and a constructor with four
    /// required slots would otherwise be four diagnostics on one line.
    fn report_missing(&mut self, missing: &[&str], range: TextRange, what: &str) {
        if missing.is_empty() {
            return;
        }
        let names: Vec<String> = missing.iter().map(|name| format!("`{name}`")).collect();
        self.diagnostics.push(Diagnostic::new(
            Code::MissingArgument,
            range,
            format!("{what} requires {}, not passed here", names.join(", ")),
        ));
    }

    /// Every argument of a call, typed once, for everything the call then
    /// asks about them.
    fn type_all<'nodes>(&mut self, arguments: &'nodes [SyntaxNode]) -> Typed<'nodes> {
        let types = arguments
            .iter()
            .map(|argument| self.type_of(argument))
            .collect();
        Typed {
            nodes: arguments,
            types,
        }
    }

    /// The type already computed for a node, or the walk if it was not one of
    /// the arguments after all.
    fn typed_or_walk(&mut self, typed: &Typed, node: &SyntaxNode) -> Type {
        match typed.of(node) {
            Some(ty) => ty,
            None => self.type_of(node),
        }
    }

    /// A call's arguments against the callee's declared parameter types.
    fn check_arguments(
        &mut self,
        params: &Params,
        pairs: &[ast::Arg],
        typed: &Typed,
        callee: &str,
        range: TextRange,
    ) {
        // Smart::Args lets an optional parameter be *passed* `undef`: the
        // rule is read before the type is, and a value that is not defined
        // returns straight out of it. So `f(x => undef)` against `my $x =>
        // { isa => 'Str', optional => 1 }` is a program that runs, and the
        // declaration is what says so.
        let undef_ok = matches!(params.source(), Some(ParamSource::Args));
        match params {
            Params::Named { params, .. } => {
                let Some(given) = self.check_named(
                    pairs,
                    typed,
                    |key| {
                        let param = params
                            .iter()
                            .find(|param| param.name == format!("${key}"))?;
                        Some(NamedSlot {
                            ty: param.ty.clone(),
                            what: format!("`{key}` of `{callee}`"),
                            undef_ok: undef_ok && is_optional(param),
                        })
                    },
                    |key, range| {
                        Diagnostic::new(
                            Code::UnknownKey,
                            range,
                            format!("`{callee}` takes no argument named `{key}`"),
                        )
                    },
                ) else {
                    return;
                };
                // `args` dies on a missing one, the same way it dies on a
                // count a signature cannot take.
                let missing: Vec<&str> = params
                    .iter()
                    .filter(|param| !param.optional && !param.ty.is_optional())
                    .map(|param| param.name.trim_start_matches('$'))
                    .filter(|name| !given.contains(name))
                    .collect();
                self.report_missing(&missing, range, &format!("`{callee}`"));
            }
            Params::Positional {
                params, invocant, ..
            } => {
                let declared: &[Param] = if *invocant && !params.is_empty() {
                    &params[1..]
                } else {
                    params
                };
                for ((index, argument), param) in typed.nodes.iter().enumerate().zip(declared) {
                    let value = typed.nth(index);
                    if undef_ok && is_optional(param) && value == Type::Undef {
                        continue;
                    }
                    self.check_value(
                        &value,
                        &param.ty,
                        argument,
                        &format!("`{}` of `{callee}`", param.name),
                    );
                }
            }
            Params::Unknown => {}
        }
    }

    /// One value against one declared slot.
    fn check_value(&mut self, value: &Type, slot: &Type, node: &SyntaxNode, what: &str) {
        let slot = slot.required();
        if value.is_unknown() || slot.is_unknown() || matches!(slot, Type::Any) {
            return;
        }
        if compatible(value, slot, self.program) {
            return;
        }
        // A literal is right there, so the two sides are both written down and
        // the contradiction is an error. An inferred value is a warning.
        self.diagnostics.push(
            Diagnostic::new(
                Code::TypeMismatch,
                node.text_range(),
                format!(
                    "`{}` (`{value}`) passed to {what}, which is declared `{slot}`",
                    source_of(node)
                ),
            )
            .about(source_of(node))
            .inferred_unless(is_literal(node)),
        );
    }

    /// A `Maybe[...]` used where a value is wanted.
    /// Drop what was known about the elements under any variable `node`
    /// mentions. Coarser than the path it changes, which `@{$h->{list}}`
    /// would take reading the dereference apart to find.
    fn forget_under(&mut self, node: &SyntaxNode) {
        for variable in std::iter::once(node.clone())
            .chain(node.descendants())
            .filter_map(Variable::cast)
        {
            if let Some(name) = variable.name() {
                self.env.forget(&Path {
                    root: (variable.sigil(), name),
                    steps: Vec::new(),
                });
            }
        }
    }

    fn warn_maybe(&mut self, ty: &Type, range: TextRange, subject: &str) {
        if !ty.is_maybe() || ty.without_undef().is_unknown() {
            return;
        }
        // The code first and the type after it: a reader scanning a list of
        // these is looking for which value to guard, and `Str|Undef` is the
        // same eight characters in every one of them.
        self.diagnostics.push(
            Diagnostic::new(
                Code::MaybeDeref,
                range,
                format!("`{subject}` may be undefined here (`{ty}`), and nothing has checked it"),
            )
            .about(subject),
        );
    }
}

/// Bind a sub's declared parameters, so its body starts with what it was told.
fn bind_params(env: &mut Env, params: &Params, package: &str) {
    match params {
        Params::Positional {
            params, invocant, ..
        } => {
            for (index, param) in params.iter().enumerate() {
                let ty = if index == 0 && *invocant {
                    invocant_type(&param.name, package)
                } else {
                    param.ty.clone()
                };
                bind(env, &param.name, ty);
            }
        }
        Params::Named {
            params, invocant, ..
        } => {
            if let Some(name) = invocant {
                bind(env, name, invocant_type(name, package));
            }
            for param in params {
                bind(env, &param.name, param.ty.clone());
            }
        }
        Params::Unknown => {}
    }
}

/// What a sub's invocant holds, by the name it was given.
///
/// Not `InstanceOf` for `$class`: it holds a *name*, and what it names is this
/// package or something below it (`docs/types.md`, INFER-9a).
fn invocant_type(name: &str, package: &str) -> Type {
    if name == "$class" {
        Type::ClassName(Some(package.to_string()))
    } else {
        Type::InstanceOf(package.to_string())
    }
}

fn bind(env: &mut Env, display: &str, ty: Type) {
    let mut chars = display.chars();
    let sigil = match chars.next() {
        Some('$') => Sigil::Scalar,
        Some('@') => Sigil::Array,
        Some('%') => Sigil::Hash,
        _ => return,
    };
    env.set(sigil, chars.as_str(), ty);
}

/// `42` is `Int`, `1.5` is `Num`, `"x"` is `Str` — and `"3"` is `Int`, because
/// that is the subtyping Perl's values actually have.
fn literal_type(node: &SyntaxNode) -> Type {
    let Some(literal) = ast::Literal::cast(node.clone()) else {
        return Type::Unknown;
    };
    if let Some(number) = literal.as_number() {
        return number_type(&number);
    }
    match literal.as_string() {
        Some(text) => numeric_type(&text).unwrap_or(Type::Str),
        // An interpolating string is a `Str` whatever it holds.
        None => Type::Str,
    }
}

/// A numeric literal's type: `Num` where it has a fractional part or an
/// exponent. In `0x`, `0b` and `0o` literals `e` is a hex digit, and the
/// exponent is a binary `p`.
fn number_type(number: &str) -> Type {
    let radix = number.len() > 1
        && number.starts_with('0')
        && matches!(
            number.as_bytes()[1],
            b'x' | b'X' | b'b' | b'B' | b'o' | b'O'
        );
    let exponent: &[char] = if radix { &['p', 'P'] } else { &['e', 'E'] };
    if number.contains('.') || number.contains(exponent) {
        Type::Num
    } else {
        Type::Int
    }
}

/// What `looks_like_number` would say about a string.
fn numeric_type(text: &str) -> Option<Type> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.parse::<i64>().is_ok() {
        return Some(Type::Int);
    }
    trimmed.parse::<f64>().ok().map(|_| Type::Num)
}

fn is_literal(node: &SyntaxNode) -> bool {
    matches!(
        node.node_kind(),
        NodeKind::LITERAL
            | NodeKind::Q_EXPR
            | NodeKind::QQ_EXPR
            | NodeKind::ANON_ARRAY
            | NodeKind::ANON_HASH
            | NodeKind::ANON_SUB_EXPR
            | NodeKind::UNDEF_EXPR
            | NodeKind::QW_EXPR
    )
}

/// Every class or role a type names.
fn collect_classes(ty: &Type, into: &mut Vec<String>) {
    match ty {
        Type::InstanceOf(name) | Type::ConsumerOf(name) => into.push(name.clone()),
        Type::ScalarRef(inner)
        | Type::ArrayRef(inner)
        | Type::HashRef(inner)
        | Type::Optional(inner) => collect_classes(inner, into),
        Type::Map(key, value) => {
            collect_classes(key, into);
            collect_classes(value, into);
        }
        Type::Tuple(members) | Type::Union(members) => {
            for member in members {
                collect_classes(member, into);
            }
        }
        Type::Dict { slots, slurpy } => {
            for (_, value) in slots {
                collect_classes(value, into);
            }
            if let Some(rest) = slurpy {
                collect_classes(rest, into);
            }
        }
        _ => {}
    }
}

/// Whether an expression is the one a parameter list was unpacked from.
fn unpacks_arguments(node: &SyntaxNode) -> bool {
    if Variable::cast(node.clone()).is_some_and(|variable| {
        variable.sigil() == Sigil::Array && variable.name().as_deref() == Some("_")
    }) {
        return true;
    }
    ast::Call::cast(node.clone()).is_some_and(|call| {
        matches!(call.callee_name().as_deref(), Some("shift" | "pop"))
            && call.args().iter().all(unpacks_arguments)
    })
}

/// Which class a type names, where it says which.
fn class_of(ty: &Type) -> Option<String> {
    match ty {
        Type::ClassName(Some(class)) => Some(class.clone()),
        Type::Union(members) => members.iter().find_map(class_of),
        _ => None,
    }
}

/// A node's source text as one line, shortened where it is long.
///
/// What goes in a message has to fit on the line the message is on, and an
/// expression written across three lines is one a reader identifies by its
/// first few tokens anyway.
fn source_of(node: &SyntaxNode) -> String {
    shortened(&squeezed(&node.text().to_string()))
}

/// Runs of whitespace as one space, and none at either end.
///
/// The text as it was *written*, not as its tokens spell it: `[keys %$map]`
/// read back without the space is `[keys%$map]`, which is a different program
/// and not something a reader can search their file for.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `LIMIT` characters, with an ellipsis where the rest was.
fn shortened(text: &str) -> String {
    const LIMIT: usize = 40;
    if text.chars().count() <= LIMIT {
        return text.to_string();
    }
    let head: String = text.chars().take(LIMIT - 1).collect();
    format!("{head}…")
}

/// Whether a type is, or may be, the name of a class.
fn names_a_class(ty: &Type) -> bool {
    match ty {
        Type::ClassName(_) => true,
        Type::Union(members) => members.iter().any(names_a_class),
        _ => false,
    }
}

/// Whether a step reaches its base through `->`.
fn arrowed(step: Option<&ast::Step>) -> bool {
    step.is_some_and(|step| {
        ast::tokens(step.node()).any(|token| token.token_kind() == TokenKind::ARROW)
    })
}

/// `Foo::Bar` in `Foo::Bar->new`.
fn bareword_class(node: &SyntaxNode) -> Option<String> {
    let call = ast::Call::cast(node.clone())?;
    if !call.args().is_empty() {
        return None;
    }
    let name = call.callee_name()?;
    looks_like_a_package(&name).then_some(name)
}

/// Whether a bareword or a literal reads as a package name.
///
/// GUESS: a package is spelled with a capital or a leading `_`.
/// Evidence: that is how CPAN spells them, while a lowercase word before `->`
/// is a call — `shift->method` — or a pragma, and `__PACKAGE__` is read
/// where it is written. `arity`'s bareword invocant takes any word, because it
/// asks the program for the sub before it says anything.
/// Wrong: a lowercase package (`main->new`) gets no class, and a capitalised
/// sub called with no arguments before `->` is taken for one.
fn looks_like_a_package(word: &str) -> bool {
    word != "__PACKAGE__"
        && word
            .chars()
            .next()
            .is_some_and(|ch| ch.is_uppercase() || ch == '_')
}

/// What an arithmetic operator does to whole numbers.
#[derive(Clone, Copy)]
enum Arith {
    /// An integer whatever it was handed: `%`.
    Integer,
    /// An integer when both sides are: `+`, `-`, `*`.
    Widening,
    /// Never an integer on that ground alone: `/`, `**`.
    Fractional,
}

/// The type of an arithmetic expression (`docs/types.md`, INFER-1a).
///
/// An operand nobody typed makes the answer one nobody typed either — `Num`
/// would be a claim, and `Int` slots are what it would be reported against.
fn arithmetic(left: Option<&Type>, right: Option<&Type>, operator: Arith) -> Type {
    let (Some(left), Some(right)) = (left, right) else {
        return Type::Unknown;
    };
    if left.is_unknown() || right.is_unknown() {
        return Type::Unknown;
    }
    match operator {
        Arith::Integer => Type::Int,
        Arith::Widening if is_integral(left) && is_integral(right) => Type::Int,
        Arith::Widening | Arith::Fractional => Type::Num,
    }
}

/// Whether every value this type has numifies to a whole number.
///
/// `Bool` is `0`, `1`, `''` and `undef`, all of which do; `undef` inside a
/// `Maybe` is the same `0`.
fn is_integral(ty: &Type) -> bool {
    match ty {
        Type::Int | Type::Bool | Type::Undef => true,
        Type::Union(members) => members.iter().all(is_integral),
        _ => false,
    }
}

/// What one element of a container holds.
fn element_of(ty: &Type) -> Type {
    match ty {
        Type::ArrayRef(element) | Type::HashRef(element) | Type::ScalarRef(element) => {
            element.as_ref().clone()
        }
        Type::Map(_, value) => value.as_ref().clone(),
        Type::Tuple(members) => Type::union(members.clone()),
        _ => Type::Unknown,
    }
}

/// Whether a parameter may be left out, however the declaration said so.
///
/// `optional => 1` and a `default` are the rule's own words; `Optional[T]` is
/// the same thing said in the type.
fn is_optional(param: &Param) -> bool {
    param.optional || param.ty.is_optional()
}

/// Whether `broad` heads a family that `narrow` belongs to (`docs/types.md`,
/// TYPE-6).
///
/// These are the types that say what *kind* of thing a value is and nothing
/// more: `Ref` is every reference, `Value` every defined non-reference,
/// `Object` every blessed one, and `Str`, `Num` and `GlobRef` each head a
/// family too. Reading them as ordinary names — equal to themselves and to
/// nothing else — is what made `[1]` fail to be a `Ref`, and a `Dict` fail to
/// be one along with it.
///
/// Set-wise this is `narrow ⊆ broad` for the non-structural types, with
/// `Bool`'s `undef` the one thing it is inexact about: `Bool` is counted into
/// `Value` and `Defined` because three of its four values are, which is the
/// overlap reading. [`is_assignable`] is the one that says otherwise.
fn heads_family_of(broad: &Type, narrow: &Type) -> bool {
    heads_kind_family_of(broad, narrow)
        || match broad {
            Type::Str => matches!(
                narrow,
                Type::Str
                    | Type::Num
                    | Type::Int
                    | Type::Enum(_)
                    | Type::ClassName(_)
                    | Type::RoleName
            ),
            Type::Num => matches!(narrow, Type::Num | Type::Int),
            _ => false,
        }
}

/// The half of [`heads_family_of`] that says what *kind* of thing a value is.
///
/// Read in reverse it is still true: a value known only as a `Ref` could be
/// any reference, so nothing is ruled out either way. The stringification
/// chain is not like that — `Int` fits a `Str` slot and a `Str` value is not
/// shown to be an `Int`, because a numeric-looking literal is already an
/// `Int` by TYPE-5b — so it is left out of this one.
fn heads_kind_family_of(broad: &Type, narrow: &Type) -> bool {
    match broad {
        Type::Defined => !matches!(narrow, Type::Undef),
        Type::Value => is_value(narrow),
        Type::Ref => is_reference(narrow),
        Type::Object => matches!(
            narrow,
            Type::Object | Type::InstanceOf(_) | Type::ConsumerOf(_) | Type::HasMethods(_)
        ),
        Type::GlobRef => matches!(narrow, Type::GlobRef | Type::FileHandle),
        _ => false,
    }
}

/// Whether a value of `value` could be in a slot declared `slot`.
///
/// "Could be", not "is": the checker reports only what it can rule out. Every
/// rule below is a *contradiction* — two shapes that cannot be the same value
/// — and anything else is silence. [`is_assignable`] is the stricter relation
/// beside it, and `docs/types.md` TYPE-7 is why the checker reports against
/// this one.
#[must_use]
pub fn compatible(value: &Type, slot: &Type, program: &Program) -> bool {
    let slot = slot.required();
    if value.is_unknown()
        || slot.is_unknown()
        || matches!(slot, Type::Any)
        || matches!(value, Type::Any)
    {
        return true;
    }
    match (value, slot) {
        // A union fits if any of its members might.
        (Type::Union(members), _) => members
            .iter()
            .any(|member| compatible(member, slot, program)),
        (_, Type::Union(members)) => members
            .iter()
            .any(|member| compatible(value, member, program)),

        // `undef` fits an `Undef` slot and a `Maybe` — and a `Bool`, whose
        // four values are `0`, `1`, `''` and `undef` in Moose and in
        // Types::Standard alike (`docs/types.md`, TYPE-5). Nothing else.
        (Type::Undef, Type::Undef | Type::Bool) | (Type::Bool, Type::Undef) => true,
        (Type::Undef, _) | (_, Type::Undef) => false,

        // A family's head accepts everything in it, and — for the families
        // that say what *kind* of thing a value is — a value known only as
        // the head could be any of them, so nothing is ruled out either way.
        (value, slot) if heads_family_of(slot, value) || heads_kind_family_of(value, slot) => true,

        // Stringification: `Int <: Num <: Str`, so a number fits a string slot
        // and never the other way round unless the string is numeric — which
        // `literal_type` already decided.
        (Type::Int, Type::Num | Type::Str | Type::Value) => true,
        (Type::Num, Type::Str | Type::Value) => true,
        (Type::Str, Type::Value) => true,
        // An `Enum`'s values *are* strings, so it meets every kind of scalar
        // whichever side each is on (`docs/types.md`, TYPE-5e). Which of them
        // it actually holds is a question about values, and this checker
        // follows shapes.
        (Type::Int | Type::Num | Type::Str | Type::Bool, Type::Enum(_))
        | (Type::Enum(_), Type::Int | Type::Num | Type::Str | Type::Bool) => true,
        // One enum fits another when every value it may hold is a value the
        // other accepts.
        (Type::Enum(value), Type::Enum(slot)) => value.iter().all(|one| slot.contains(one)),
        (Type::Str, Type::ClassName(_) | Type::RoleName) => true,
        (Type::ClassName(_) | Type::RoleName, Type::Str) => true,
        // `ClassName['Child']` is a `ClassName`, and it is a `ClassName['Base']`
        // when `Child` inherits from `Base` — the same nominal test an
        // `InstanceOf` gets, one level up.
        (Type::ClassName(_), Type::ClassName(None)) => true,
        (Type::ClassName(Some(value)), Type::ClassName(Some(slot))) => {
            value == slot
                || !program.knows_package(slot)
                || !program.ancestry_is_known(value)
                || program.isa(value, slot)
        }

        // Bool is nominal: `0`, `1`, `''` and `undef` are the values it has,
        // and three of those four are numbers or strings — so it meets both,
        // whichever side each is on (`docs/types.md`, TYPE-5c).
        (Type::Bool, Type::Int | Type::Num | Type::Str)
        | (Type::Int | Type::Num | Type::Str, Type::Bool) => true,

        // A reference and a value are never the same thing.
        (value, slot) if is_reference(value) && is_value(slot) => false,
        (value, slot) if is_value(value) && is_reference(slot) => false,

        // `Value` is a defined non-reference (Types::Standard), so a reference
        // is never one. That is the whole of what `Value` rules out; anything
        // else it is asked about it accepts, which is what the last arm does
        // for it. `Defined` rules out exactly `undef`, which the `Undef` arm
        // above has already said.
        (value, Type::Value) | (Type::Value, value) if is_reference(value) => false,

        (Type::ArrayRef(_) | Type::Tuple(_), Type::HashRef(_) | Type::Dict { .. }) => false,
        (Type::HashRef(_) | Type::Dict { .. }, Type::ArrayRef(_) | Type::Tuple(_)) => false,
        (Type::CodeRef, Type::ArrayRef(_) | Type::HashRef(_) | Type::Dict { .. }) => false,
        (Type::ArrayRef(_) | Type::HashRef(_) | Type::Dict { .. }, Type::CodeRef) => false,

        (Type::ArrayRef(left), Type::ArrayRef(right)) => compatible(left, right, program),
        (Type::HashRef(left), Type::HashRef(right)) => compatible(left, right, program),
        (Type::Dict { .. }, Type::HashRef(_)) | (Type::HashRef(_), Type::Dict { .. }) => true,
        (Type::Tuple(_), Type::ArrayRef(_)) | (Type::ArrayRef(_), Type::Tuple(_)) => true,

        // `Map[K, V]` is a hash whose keys are also constrained. Against a
        // `HashRef` only the value side is comparable, and a `Dict` names its
        // keys one at a time, so it is compared the way a `Dict` and a
        // `HashRef` are — not at all (`docs/types.md`, TYPE-4c).
        (Type::Map(value_key, value_item), Type::Map(slot_key, slot_item)) => {
            compatible(value_key, slot_key, program) && compatible(value_item, slot_item, program)
        }
        (Type::Map(_, left), Type::HashRef(right)) | (Type::HashRef(left), Type::Map(_, right)) => {
            compatible(left, right, program)
        }
        (Type::Dict { .. }, Type::Map(_, _)) | (Type::Map(_, _), Type::Dict { .. }) => true,

        // Two `Dict`s: every slot the declaration names has to be there and to
        // fit (`docs/types.md`, TYPE-4d). Keys the declaration does not name
        // are not a contradiction — the value's are open unless it says
        // otherwise, and an inferred hash always says otherwise (TYPE-4).
        (
            Type::Dict {
                slots: value_slots,
                slurpy: value_slurpy,
            },
            Type::Dict {
                slots: slot_slots,
                slurpy: _,
            },
        ) => slot_slots.iter().all(|(key, declared)| {
            match value_slots.iter().find(|(name, _)| name == key) {
                Some((_, held)) => compatible(held, declared.required(), program),
                // Absent: fine if the slot may be left out, and fine if the
                // value is open, since an open hash may hold the key after all.
                None => declared.is_optional() || value_slurpy.is_some(),
            }
        }),

        // Type::Tiny has one regexp type under two names.
        (Type::RegexpRef, Type::InstanceOf(class)) | (Type::InstanceOf(class), Type::RegexpRef)
            if class == "Regexp" =>
        {
            true
        }

        (Type::InstanceOf(left), Type::InstanceOf(right)) => {
            // Both classes have to be known before a "no" means anything, and
            // the value's chain has to be all of it: a class whose parent the
            // run never read may inherit the slot's class through it
            // (`docs/types.md`, TYPE-7d).
            if !program.knows_package(right) || !program.ancestry_is_known(left) {
                return true;
            }
            program.isa(left, right)
        }
        // A bareword nothing declares reads as a class name (TYPE-3), which is
        // also how an unread type library's structured type arrives here. Any
        // reference could be an object of a class the program never saw, so
        // there is nothing to rule out.
        (value, Type::InstanceOf(class)) | (Type::InstanceOf(class), value)
            if is_reference(value) && !program.knows_package(class) =>
        {
            true
        }
        (Type::InstanceOf(_), Type::Object) => true,
        (Type::Object, Type::InstanceOf(_)) => true,

        (left, right) => left == right || !is_settled(left) || !is_settled(right),
    }
}

/// Whether every value of `value` is a value of `slot` — set inclusion, which
/// is what an assignment would have to satisfy (`docs/types.md`, TYPE-7).
///
/// The strict relation beside [`compatible`], and **not** the one the checker
/// reports against. The two differ wherever a type holds more than the slot
/// does without contradicting it: a `Str|ArrayRef[Str]` may be the `Str` the
/// slot wanted and may not, and `Bool` holds an `undef` that a `Value` does
/// not. Silence there is the checker's stance (`docs/types.md`, POLICY-1), so
/// this exists to be asked rather than to be enforced — by a stricter reading
/// later, and by the tests that hold the two relations against each other.
#[must_use]
pub fn is_assignable(value: &Type, slot: &Type, program: &Program) -> bool {
    let slot = slot.required();
    let value = value.required();
    // Neither side is a claim, so there is nothing to fail. `Any` on the
    // value side is one of these: a signature's parameters are all `Any`
    // because a signature says nothing about types (`docs/types.md`,
    // ANNOT-5), so it reaches here meaning "unannotated" rather than "every
    // value there is".
    if value.is_unknown()
        || slot.is_unknown()
        || matches!(slot, Type::Any)
        || matches!(value, Type::Any)
    {
        return true;
    }
    if value == slot {
        return true;
    }
    match (value, slot) {
        // The whole of the difference: *every* value the union may hold has
        // to be one the slot takes.
        (Type::Union(members), _) => members
            .iter()
            .all(|member| is_assignable(member, slot, program)),
        (_, Type::Union(members)) => members
            .iter()
            .any(|member| is_assignable(value, member, program)),

        (Type::Undef, Type::Bool) => true,
        (Type::Undef, _) => false,
        // `Bool` is `0`, `1`, `''` and `undef`. The `undef` is why it is not a
        // `Value`, not a `Defined` and not a `Str`, however much the other
        // three are.
        (Type::Bool, _) => false,

        (value, slot) if heads_family_of(slot, value) => true,

        (Type::ScalarRef(value), Type::ScalarRef(slot)) => is_assignable(value, slot, program),
        (Type::ArrayRef(value), Type::ArrayRef(slot)) => is_assignable(value, slot, program),
        (Type::Tuple(members), Type::ArrayRef(slot)) => members
            .iter()
            .all(|member| is_assignable(member, slot, program)),
        (Type::Tuple(value), Type::Tuple(slot)) => {
            value.len() == slot.len()
                && value
                    .iter()
                    .zip(slot)
                    .all(|(value, slot)| is_assignable(value, slot, program))
        }
        (Type::HashRef(value), Type::HashRef(slot) | Type::Map(_, slot)) => {
            is_assignable(value, slot, program)
        }
        (Type::Map(_, value), Type::HashRef(slot)) => is_assignable(value, slot, program),
        (Type::Map(value_key, value_item), Type::Map(slot_key, slot_item)) => {
            is_assignable(value_key, slot_key, program)
                && is_assignable(value_item, slot_item, program)
        }
        (Type::Dict { slots, slurpy }, Type::HashRef(slot) | Type::Map(_, slot)) => {
            slots.iter().all(|(_, ty)| is_assignable(ty, slot, program))
                && slurpy
                    .as_ref()
                    .is_none_or(|rest| is_assignable(rest, slot, program))
        }
        // Every key the slot names has to be there and to fit, and a key it
        // does not name has to be one it allows.
        (
            Type::Dict {
                slots: held,
                slurpy: extra,
            },
            Type::Dict {
                slots: declared,
                slurpy: allowed,
            },
        ) => {
            let names_it = |key: &str| declared.iter().any(|(name, _)| name == key);
            declared.iter().all(
                |(key, want)| match held.iter().find(|(name, _)| name == key) {
                    Some((_, have)) => is_assignable(have, want.required(), program),
                    None => want.is_optional(),
                },
            ) && (allowed.is_some()
                || (extra.is_none() && held.iter().all(|(key, _)| names_it(key))))
        }

        // Type::Tiny has one regexp type under two names.
        (Type::RegexpRef, Type::InstanceOf(class)) | (Type::InstanceOf(class), Type::RegexpRef) => {
            class == "Regexp"
        }
        (Type::InstanceOf(value), Type::InstanceOf(slot)) => {
            // A class the run never read is one nothing can be shown about.
            if !program.knows_package(value) || !program.knows_package(slot) {
                return true;
            }
            program.isa(value, slot)
        }
        (Type::Enum(value), Type::Enum(slot)) => value.iter().all(|one| slot.contains(one)),

        _ => false,
    }
}

fn is_reference(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Ref
            | Type::ScalarRef(_)
            | Type::ArrayRef(_)
            | Type::Tuple(_)
            | Type::HashRef(_)
            | Type::Dict { .. }
            | Type::Map(_, _)
            | Type::CodeRef
            | Type::RegexpRef
            | Type::GlobRef
            | Type::Object
            | Type::InstanceOf(_)
            | Type::ConsumerOf(_)
            | Type::HasMethods(_)
    )
}

fn is_value(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Str
            | Type::Num
            | Type::Int
            | Type::Bool
            | Type::ClassName(_)
            | Type::RoleName
            | Type::Enum(_)
    )
}

/// Whether a type says enough for a "no" to mean anything.
///
/// A family's head says as much as its members do — `Defined` and `Value` each
/// rule something out — so they are settled too, and the arm above them is
/// what compares them.
fn is_settled(ty: &Type) -> bool {
    is_value(ty) || is_reference(ty) || matches!(ty, Type::Undef | Type::Defined | Type::Value)
}

// ----- narrowing -----

/// What a condition says about the variables in it, on each side of it
/// (`docs/typecheck.md`, "Narrowing").
///
/// A **fixed list of shapes** rather than a general theorem, because the
/// diagnostic it feeds — `maybe-deref` — is the checker's most useful and its
/// most likely false positive. What is new against the flat scan this
/// replaced is that the list is read *structurally*: a condition is a tree,
/// and `!`, `||` and a call nobody read all change what its parts say.
#[derive(Debug, Default)]
struct Narrowing {
    /// What holds however the condition went, because the part of it that
    /// says so was evaluated either way: `!$x->name` ran the call before it
    /// negated the answer.
    certain: Vec<Fact>,
    /// What holds only where the condition was true.
    when_true: Vec<Fact>,
    /// What holds only where it was false. Most shapes here have none — `ref
    /// $x` failing leaves `$x` a perfectly good non-reference — and the side
    /// exists because `!` swaps the two, which is how a negation stops
    /// claiming anything.
    when_false: Vec<Fact>,
}

type Fact = (Subject, Claim);

/// What a fact says of its subject.
#[derive(Debug, Clone)]
enum Claim {
    /// It has this type now.
    Is(Type),
    /// It was false. That narrows no type — `''` and `0` are false too — but
    /// it rules out the alternatives of a tie where it is a reference.
    Falsy,
    /// It was not defined.
    Undefined,
}

/// What a fact is about: a variable, or an element reached by constant
/// subscripts (`docs/types.md`, NARROW-9).
#[derive(Debug, Clone)]
enum Subject {
    Variable(Sigil, String),
    Path(Path),
}

impl Narrowing {
    /// One fact, learned where the condition held.
    fn when_true(fact: Fact) -> Self {
        Narrowing {
            when_true: vec![fact],
            ..Narrowing::default()
        }
    }

    /// One fact that holds whichever way the condition went.
    fn certain(fact: Fact) -> Self {
        Narrowing {
            certain: vec![fact],
            ..Narrowing::default()
        }
    }

    fn swapped(self) -> Self {
        Narrowing {
            certain: self.certain,
            when_true: self.when_false,
            when_false: self.when_true,
        }
    }

    /// Two parts that are *both* evaluated — a comparison, a parenthesised
    /// list. What either says where it held holds where the whole did.
    fn both(mut self, other: Self) -> Self {
        self.certain.extend(other.certain);
        self.when_true.extend(other.when_true);
        // Which of the two made the whole false is not known.
        self.when_false = Vec::new();
        self
    }

    /// `A && B`. B runs only where A held, so what B says — including what it
    /// says merely by running — belongs to the true side and nowhere else.
    fn and(mut self, other: Self) -> Self {
        self.when_true.extend(other.certain);
        self.when_true.extend(other.when_true);
        self.when_false = Vec::new();
        self
    }

    /// `A || B`. The whole may hold because A did, so neither part's fact is
    /// one the true side can claim; B runs only where A failed.
    fn or(mut self, other: Self) -> Self {
        self.when_true = Vec::new();
        self.when_false.extend(other.certain);
        self.when_false.extend(other.when_false);
        self
    }

    fn apply_true(&self, env: &mut Env) {
        for (subject, claim) in self.certain.iter().chain(&self.when_true) {
            env.narrow(subject, claim);
        }
    }

    fn apply_false(&self, env: &mut Env) {
        for (subject, claim) in self.certain.iter().chain(&self.when_false) {
            env.narrow(subject, claim);
        }
    }
}

/// Read a condition for what it says (`docs/types.md`, NARROW).
fn narrowing(env: &Env, node: &SyntaxNode) -> Narrowing {
    match node.node_kind() {
        NodeKind::PREFIX_EXPR => {
            let negated = ast::tokens(node).any(|token| {
                matches!(
                    token.token_kind(),
                    TokenKind::LOGICAL_NOT | TokenKind::NOT_KW
                )
            });
            let inner = node
                .children()
                .next()
                .map_or_else(Narrowing::default, |child| narrowing(env, &child));
            if negated {
                inner.swapped()
            } else {
                inner
            }
        }
        NodeKind::BINARY_EXPR => {
            let view = ast::BinaryExpr::cast(node.clone()).expect("kind checked");
            let left = view
                .left()
                .map_or_else(Narrowing::default, |left| narrowing(env, &left));
            let right = view
                .right()
                .map_or_else(Narrowing::default, |right| narrowing(env, &right));
            match view.operator() {
                Some(
                    TokenKind::LOGICAL_OR
                    | TokenKind::OR_KW
                    | TokenKind::DEFINED_OR
                    | TokenKind::XOR_KW,
                ) => left.or(right),
                _ => left.and(right),
            }
        }
        // `defined $x`, `blessed $x`, `ref $x`, `exists $h{k}`. Any other call
        // is one nobody here read: `validate($x)` may well be a defined-ness
        // check and may well be the opposite, and a guess either way is a
        // guess about a body this pass never opened.
        NodeKind::CALL_EXPR | NodeKind::LIST_CALL_EXPR => {
            let Some(call) = ast::Call::cast(node.clone()) else {
                return Narrowing::default();
            };
            let name = call.callee_name().unwrap_or_default();
            if !matches!(name.as_str(), "defined" | "blessed" | "ref" | "exists") {
                return Narrowing::default();
            }
            let arguments = operands(&call);
            // `defined` with nothing after it is `defined $_`, which is what
            // `grep { defined }` means and how half a corpus writes it.
            if arguments.is_empty() && name == "defined" {
                let narrowed = env.get(Sigil::Scalar, "_").without_undef();
                return Narrowing::when_true((
                    Subject::Variable(Sigil::Scalar, "_".to_string()),
                    Claim::Is(narrowed),
                ));
            }
            let mut found = Narrowing::default();
            for argument in arguments.iter().cloned() {
                // `defined $x->{k}` narrows `$x` too.
                let base = ast::SubscriptChain::cast(argument.clone())
                    .map_or_else(|| argument.clone(), |chain| chain.base().clone());
                if let Some(fact) = defined_fact(env, &base) {
                    found = found.both(Narrowing::when_true(fact));
                }
                // And `$x->{k}` itself — except under `exists`, which says the
                // key is there and nothing about what it holds.
                if name != "exists" && base != argument {
                    if let Some(fact) = defined_fact(env, &argument) {
                        found = found.both(Narrowing::when_true(fact));
                    }
                }
                // And `defined $x->name` narrows `$x`, because the call had
                // to happen for there to be anything to ask about. An element
                // handed to the call is not a truth test of it, which is what
                // reading it as a condition of its own would say.
                let said = if Path::of(&argument).is_some() {
                    argument
                        .children()
                        .map(|child| narrowing(env, &child))
                        .fold(Narrowing::default(), Narrowing::both)
                } else {
                    narrowing(env, &argument)
                };
                found = found.both(said);
            }
            // `defined $x` failing says `$x` is undef, which no type says
            // more of than it already did, but which picks a tie's side.
            if name == "defined" {
                if let [only] = arguments.as_slice() {
                    if let Some(subject @ Subject::Variable(..)) = subject_of(only) {
                        found.when_false.push((subject, Claim::Undefined));
                    }
                }
            }
            found
        }
        // `$x->isa('Foo')` says what `$x` is; any other method call says only
        // that its invocant was there to be called.
        NodeKind::METHOD_CALL_EXPR => {
            let Some(call) = ast::MethodCall::cast(node.clone()) else {
                return Narrowing::default();
            };
            let Some(invocant) = call.invocant() else {
                return Narrowing::default();
            };
            if call.method_name().as_deref() == Some("isa") {
                if let (Some(subject), Some(class)) = (
                    subject_of(&invocant),
                    call.args().first().and_then(ast::key_text),
                ) {
                    return Narrowing::when_true((subject, Claim::Is(Type::InstanceOf(class))));
                }
            }
            // The call happened, so its invocant was not `undef` — whichever
            // way the condition then went.
            defined_fact(env, &invocant).map_or_else(Narrowing::default, Narrowing::certain)
        }
        // `if ($x)` — the truth test itself, which says something only where
        // it passed.
        NodeKind::SCALAR_VAR => {
            let Some(fact) = defined_fact(env, node) else {
                return Narrowing::default();
            };
            Narrowing {
                when_false: vec![(fact.0.clone(), Claim::Falsy)],
                ..Narrowing::when_true(fact)
            }
        }
        // `if ($h->{k})`: the element, where it held, and whatever reading
        // it said about the chain on the way (`$h` was there to subscript).
        NodeKind::HASH_SUBSCRIPT_EXPR | NodeKind::ARRAY_SUBSCRIPT_EXPR
            if Path::of(node).is_some() =>
        {
            let inner = node
                .children()
                .map(|child| narrowing(env, &child))
                .fold(Narrowing::default(), Narrowing::both);
            match defined_fact(env, node) {
                Some(fact) => inner.both(Narrowing::when_true(fact)),
                None => inner,
            }
        }
        // Everything else is walked through: a parenthesised condition, a
        // comparison whose operands are both evaluated, a subscript chain.
        // Stopping here instead would lose `ref $x eq 'HASH'`, which is the
        // shape half of this list exists for.
        _ => {
            let mut parts = node.children().map(|child| narrowing(env, &child));
            let Some(first) = parts.next() else {
                return Narrowing::default();
            };
            match parts.next() {
                // A wrapper around one expression *is* that expression, both
                // sides of it included: a `!` inside a parenthesised condition
                // still has a failure that says something.
                None => first,
                Some(second) => parts.fold(first.both(second), Narrowing::both),
            }
        }
    }
}

/// The one expression a block holds, or `None` where it holds anything else.
///
/// What `grep { ... }` tests. A block of several statements has a value — its
/// last — but reading only that as a narrowing would claim the earlier ones
/// said nothing, and one of them may well be what decides the answer.
fn block_condition(block: &SyntaxNode) -> Option<SyntaxNode> {
    let only = sole_child(block)?;
    (only.node_kind() == NodeKind::EXPR_STMT)
        .then(|| sole_expression(&only))
        .flatten()
}

/// Whether a statement's modifier runs it where its condition held (`if`,
/// `while`) or where it did not (`unless`, `until`), or `None` where the
/// condition says nothing about the statement.
///
/// `for` binds `$_` rather than testing anything. `do { ... } while COND` runs
/// its block once before the first test, so the block is not read under it.
fn modifier_runs_where_held(statement: &SyntaxNode, modifier: &SyntaxNode) -> Option<bool> {
    let keyword = ast::tokens(modifier).next()?.token_kind();
    let looped = matches!(keyword, TokenKind::WHILE_KW | TokenKind::UNTIL_KW);
    if looped
        && statement_body(statement).is_some_and(|body| body.node_kind() == NodeKind::DO_BLOCK_EXPR)
    {
        return None;
    }
    match keyword {
        TokenKind::IF_KW | TokenKind::WHILE_KW => Some(true),
        TokenKind::UNLESS_KW | TokenKind::UNTIL_KW => Some(false),
        _ => None,
    }
}

/// The expression a statement is made of, without its modifier, or `None`
/// where it is a list of several.
fn statement_body(statement: &SyntaxNode) -> Option<SyntaxNode> {
    let body = statement
        .children()
        .find(|child| child.node_kind() != NodeKind::STMT_MODIFIER)?;
    match body.node_kind() {
        NodeKind::LIST_EXPR => sole_child(&body),
        _ => Some(body),
    }
}

/// `$x` without its `undef`, if `$x` is a variable or a path at all.
///
/// A path nothing has narrowed yet is narrowed to `Defined`, which is what
/// the condition says of it: the walk keeps whichever of that and the
/// element's own type says more ([`Pass::subscript`]).
fn defined_fact(env: &Env, node: &SyntaxNode) -> Option<Fact> {
    let subject = subject_of(node)?;
    let narrowed = env.get_subject(&subject, || Type::Defined).without_undef();
    Some((subject, Claim::Is(narrowed)))
}

/// The variable or the path a node names.
fn subject_of(node: &SyntaxNode) -> Option<Subject> {
    if let Some(variable) = Variable::cast(node.clone()) {
        return Some(Subject::Variable(variable.sigil(), variable.name()?));
    }
    Path::of(node).map(Subject::Path)
}

// ----- builtins -----

/// What a call was handed, whether or not it has an argument list.
///
/// `f(1, 2)` and `f 1, 2` both hold a `LIST_EXPR`; perl's named unary
/// operators do not. `scalar @a` and `values %$h` hang their one operand
/// beside the name, so [`ast::Call::args`] finds nothing and the operand has
/// to be read off the call's own children.
fn operands(call: &ast::Call) -> Vec<SyntaxNode> {
    let arguments = call.args();
    if !arguments.is_empty() {
        return arguments;
    }
    call.syntax()
        .children()
        .filter(|child| child.node_kind() != NodeKind::SUB_NAME)
        .collect()
}

/// Whether `scalar` was handed a container, whose scalar value is its count.
///
/// An array, a hash, and the three spellings of a dereference to one.
/// `scalar $$ref` is not one of them, and neither is a call.
fn counts_elements(node: &SyntaxNode) -> bool {
    match node.node_kind() {
        NodeKind::ARRAY_VAR | NodeKind::HASH_VAR => true,
        NodeKind::DEREF_EXPR | NodeKind::BLOCK_DEREF_EXPR | NodeKind::POSTFIX_DEREF_EXPR => {
            ast::tokens(node).any(|token| {
                matches!(
                    token.token_kind(),
                    TokenKind::ARRAY_SIGIL | TokenKind::HASH_SIGIL
                )
            })
        }
        _ => false,
    }
}

/// What a builtin gives back in scalar context.
///
/// Derived from the argument-shape table the parser already keeps
/// (`grammar/builtins.rs`) and extended with a return column, which is the
/// only thing the checker needed from it. Only the ones whose answer is worth
/// having are listed; anything else is `Unknown` and silent.
fn builtin_return(name: &str) -> Option<Type> {
    Some(match name {
        "length" | "index" | "rindex" | "ord" | "int" | "time" | "fileno" | "system" => Type::Int,
        "abs" | "sqrt" | "atan2" | "sin" | "cos" | "exp" | "log" | "rand" => Type::Num,
        "lc" | "uc" | "lcfirst" | "ucfirst" | "chr" | "sprintf" | "join" | "substr"
        | "quotemeta" | "ref" => Type::Str,
        "defined" | "exists" | "wantarray" | "eof" => Type::Bool,
        "sort" | "reverse" | "map" | "grep" | "split" => Type::Unknown,
        // `scalar`, `keys` and `values` are not here: their answer depends on
        // what they were handed or on the context they sit in, so they are
        // answered where those are known — `Pass::call` and
        // `Pass::list_element`.
        _ => return None,
    })
}

/// The join of an `if` chain's branches, as the chain's own tail.
///
/// A chain with no `else` is opaque whatever its branches said, because the
/// value of a false `if` is its condition's.
fn join_tails(tails: &[Tail], has_else: bool) -> Tail {
    if !has_else {
        return Tail::Opaque;
    }
    let mut sites = Sites::default();
    for tail in tails {
        if !sites.push_tail(tail) {
            return Tail::Opaque;
        }
    }
    if sites.scalar.is_empty() {
        // Every branch returned or died, so nothing falls out of the chain.
        return Tail::Left;
    }
    Tail::Value {
        ty: Type::union(sites.scalar),
        shape: join_shapes(sites.list),
        invocant: sites.invocant,
    }
}

/// Whether a sub's body ends in a call control does not come back from to
/// the sub's caller: `die`, `croak`, `exit`, `->throw`, but not `return` or a
/// `goto` that hands the call on. Only the last statement is read, and only
/// without a modifier, the same reading `Pass::block_leaves` gives a branch.
pub(crate) fn never_comes_back(body: &SyntaxNode) -> bool {
    body.children()
        .last()
        .filter(|last| last.node_kind() == NodeKind::EXPR_STMT)
        .and_then(|last| sole_expression(&last))
        .is_some_and(|expression| {
            leaves(&expression)
                && !ast::Call::cast(expression).is_some_and(|call| {
                    matches!(call.callee_name().as_deref(), Some("return" | "goto"))
                })
        })
}

/// Whether a call is one control does not come back from.
///
/// `throw` is here as a method as well as a bareword: `My::Error->throw(...)`
/// is how a class-based exception is raised, and it is the same bottom.
fn leaves(node: &SyntaxNode) -> bool {
    if let Some(call) = ast::Call::cast(node.clone()) {
        return matches!(
            call.callee_name().as_deref(),
            Some("return" | "die" | "croak" | "confess" | "throw" | "exit" | "goto")
        );
    }
    ast::MethodCall::cast(node.clone())
        .and_then(|call| call.method_name())
        .as_deref()
        == Some("throw")
}

/// The scalar a substitution writes back into, where it writes into one.
///
/// `$x =~ s/…/…/` and `$x =~ tr/…/…/` assign to `$x`; a bare match (`$x =~
/// /…/`) only reads it, and `s/…/…/r` hands back a copy. A target that is
/// not a plain variable — `$h->{k} =~ s/…/…/` — is not one this records,
/// the same rule assignment holds to.
fn substituted_target(node: &SyntaxNode) -> Option<Variable> {
    let mut children = node.children();
    let target = children.next()?;
    let operator = children.next()?;
    if !matches!(operator.node_kind(), NodeKind::S_EXPR | NodeKind::TR_EXPR) {
        return None;
    }
    let returns_a_copy = ast::tokens(&operator)
        .any(|token| token.token_kind() == TokenKind::REGEX_FLAGS && token.text().contains('r'));
    if returns_a_copy {
        return None;
    }
    Variable::cast(target).filter(|variable| variable.sigil() == Sigil::Scalar)
}

/// The sub a `goto` names, where it names one at all.
///
/// `goto &bar` and `goto &Other::bar` put a `CODE_VAR` here, which is the
/// whole of the resolvable set: a dereference (`&$code`, `&{$x}`), a plain
/// scalar (`goto $code`) and a label all arrive as something else.
fn goto_target(node: &SyntaxNode) -> Option<String> {
    if node.node_kind() != NodeKind::CODE_VAR {
        return None;
    }
    ast::Variable::cast(node.clone())?.name()
}

/// The one expression a statement is, past the `LIST_EXPR` that wraps it.
fn sole_expression(statement: &SyntaxNode) -> Option<SyntaxNode> {
    let only = sole_child(statement)?;
    if only.node_kind() == NodeKind::LIST_EXPR {
        return sole_child(&only);
    }
    Some(only)
}

/// The node's only child, or `None` when it has none or several.
fn sole_child(node: &SyntaxNode) -> Option<SyntaxNode> {
    let mut children = node.children();
    let only = children.next()?;
    children.next().is_none().then_some(only)
}

/// What one target of a list assignment is bound to
/// (`docs/return-inference.md`, "Consumers").
///
/// `Fixed` hands slot `i` to target `i`, and a target past the end of a known
/// length is `Undef` — which is what perl leaves there. `Of` does not know the
/// length, so a scalar target may be the one that was not there and is
/// `Maybe[T]`. An `@rest` or a `%opts` takes everything from its position on.
fn bound_from(shape: &ListShape, sigil: Sigil, index: usize) -> Type {
    match sigil {
        Sigil::Array => {
            let members = match shape {
                ListShape::Fixed(types) => types.iter().skip(index).cloned().collect(),
                other => other.members(),
            };
            let element = Type::union(members);
            if element.is_unknown() {
                // The array is bound to what its element type is read off
                // (`element_of`), so an unknown element is an unknown array
                // rather than an `ArrayRef[Unknown]` that would then be
                // compared against slots as a reference.
                Type::Unknown
            } else {
                Type::ArrayRef(Box::new(element))
            }
        }
        // A hash built from a list is key/value pairs, and nothing here reads
        // them.
        Sigil::Hash => Type::Unknown,
        // An alternation answers slot-wise: a binding takes one position, and
        // the correlation between positions is a tie the assignment records
        // beside it (`Tie`).
        _ => match shape.slots() {
            Some(slots) => slots.get(index).cloned().unwrap_or(Type::Undef),
            None => match shape {
                ListShape::Of(ty) => Type::maybe(ty.clone()),
                _ => Type::Unknown,
            },
        },
    }
}

/// Whether a dereference is a hash's rather than an array's.
fn has_hash_sigil(node: &SyntaxNode) -> bool {
    ast::tokens(node).any(|token| {
        matches!(
            token.token_kind(),
            TokenKind::HASH_SIGIL | TokenKind::POSTFIX_DEREF_HASH
        )
    })
}

/// Whether an expression is a list rather than one value.
fn is_plural(node: &SyntaxNode) -> bool {
    crate::arity::value_kind(node) == crate::arity::ValueKind::List
}

/// The two branches of `wantarray ? LIST : SCALAR`, in that order.
fn wantarray_branches(node: &SyntaxNode) -> Option<(SyntaxNode, SyntaxNode)> {
    if node.node_kind() != NodeKind::TERNARY_EXPR {
        return None;
    }
    let mut children = node.children();
    let condition = children.next()?;
    let asked = ast::Call::cast(condition).and_then(|call| call.callee_name());
    if asked.as_deref() != Some("wantarray") {
        return None;
    }
    Some((children.next()?, children.next()?))
}

/// The shape of several things in a row.
///
/// One element whose length is not known makes the whole thing an `Of`,
/// because from there on nobody knows which slot is which.
fn concatenated(shapes: &[ListShape]) -> ListShape {
    let mut slots = Vec::new();
    for shape in shapes {
        // An alternation concatenates slot-wise: `(f(), g())` puts the two
        // side by side, and which alternative `f` took says nothing about
        // which slot of the result is which.
        match shape.slots() {
            Some(types) => slots.extend(types),
            None => {
                let members: Vec<Type> = shapes.iter().flat_map(ListShape::members).collect();
                return ListShape::of(Type::union(members));
            }
        }
    }
    ListShape::fixed(slots)
}

/// What a `return` hands back, with a single wrapping parenthesis taken off.
///
/// `return (A, B)` is a list of two rather than one parenthesised value, and
/// reading it flat is what lets both halves of the site come out of one walk
/// of it: a second walk of the parenthesis would report every diagnostic
/// inside it twice.
fn returned_values(call: &ast::Call) -> Vec<SyntaxNode> {
    let arguments = call.args();
    let [only] = arguments.as_slice() else {
        return arguments;
    };
    if only.node_kind() != NodeKind::PAREN_EXPR {
        return arguments;
    }
    match ast::ParenExpr::cast(only.clone()).and_then(|view| view.inner()) {
        // `return ()` hands back an empty list, and no value at all.
        None => Vec::new(),
        Some(inner) if inner.node_kind() == NodeKind::LIST_EXPR => {
            let elements: Vec<SyntaxNode> = inner.children().collect();
            if elements.len() > 1 {
                elements
            } else {
                arguments
            }
        }
        Some(_) => arguments,
    }
}

/// Whether an expression is a call, whose list shape is the callee's business.
fn is_a_call(node: &SyntaxNode) -> bool {
    matches!(
        node.node_kind(),
        NodeKind::CALL_EXPR
            | NodeKind::LIST_CALL_EXPR
            | NodeKind::CODE_CALL_EXPR
            | NodeKind::BLOCK_CALL_EXPR
            | NodeKind::METHOD_CALL_EXPR
    )
}

/// Whether a call's list shape is its argument's rather than a callee's.
fn reads_its_list(node: &SyntaxNode) -> bool {
    let name = ast::Call::cast(node.clone())
        .and_then(|call| call.callee_name())
        .or_else(|| {
            node.children()
                .find_map(ast::SubName::cast)
                .map(|name| name.text())
        });
    matches!(
        name.as_deref(),
        Some("map" | "grep" | "sort" | "reverse" | "keys" | "values")
    )
}

/// `$_[0]` — the first argument, which is the invocant of a sub that unpacks
/// nothing.
fn is_first_argument(node: &SyntaxNode) -> bool {
    let Some(chain) = ast::SubscriptChain::cast(node.clone()) else {
        return false;
    };
    let is_arguments = Variable::cast(chain.base().clone())
        .is_some_and(|view| view.sigil() == Sigil::Scalar && view.name().as_deref() == Some("_"));
    let steps = chain.steps();
    is_arguments
        && !arrowed(steps.first())
        && matches!(steps, [ast::Step::Array { index: Some(0), .. }])
}

/// Whether `InstanceOf[package]` is one of the things a type may be.
fn holds_own_class(ty: &Type, package: &str) -> bool {
    match ty {
        Type::InstanceOf(name) => name == package,
        Type::Union(members) => members
            .iter()
            .any(|member| holds_own_class(member, package)),
        Type::Optional(inner) => holds_own_class(inner, package),
        _ => false,
    }
}

/// The same shape with the invocant marker replaced in each of its slots.
fn shape_with_invocant(shape: &ListShape, own: &str, class: &str) -> ListShape {
    match shape {
        ListShape::Fixed(types) => ListShape::Fixed(
            types
                .iter()
                .map(|ty| with_invocant(ty, own, class))
                .collect(),
        ),
        ListShape::Of(ty) => ListShape::Of(with_invocant(ty, own, class)),
        other => other.clone(),
    }
}

/// The same type with the invocant marker replaced by the receiver's class.
///
/// The substitution `constructs_own_class` performs for `new`, for the same
/// reason: `Child->new->set_x(1)` is a `Child`, and telling the caller `Base`
/// is an `unknown-method` on the next link of the chain.
fn with_invocant(ty: &Type, own: &str, class: &str) -> Type {
    match ty {
        Type::InstanceOf(name) if name == own => Type::InstanceOf(class.to_string()),
        Type::Union(members) => Type::union(
            members
                .iter()
                .map(|member| with_invocant(member, own, class))
                .collect(),
        ),
        Type::Optional(inner) => Type::Optional(Box::new(with_invocant(inner, own, class))),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests;
