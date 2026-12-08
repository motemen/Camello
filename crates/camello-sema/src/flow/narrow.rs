//! What a condition says about the variables it tests, for the branch that
//! runs where it holds and the one that runs where it does not.

use super::*;

/// What a condition says about the variables in it, on each side of it
/// (`docs/typecheck.md`, "Narrowing").
///
/// A **fixed list of shapes** rather than a general theorem, because the
/// diagnostic it feeds — `maybe-deref` — is the checker's most useful and its
/// most likely false positive. What is new against the flat scan this
/// replaced is that the list is read *structurally*: a condition is a tree,
/// and `!`, `||` and a call nobody read all change what its parts say.
#[derive(Debug, Default)]
pub(super) struct Narrowing {
    /// What holds however the condition went, because the part of it that
    /// says so was evaluated either way: `!$x->name` ran the call before it
    /// negated the answer.
    pub(super) certain: Vec<Fact>,
    /// What holds only where the condition was true.
    pub(super) when_true: Vec<Fact>,
    /// What holds only where it was false. Most shapes here have none — `ref
    /// $x` failing leaves `$x` a perfectly good non-reference — and the side
    /// exists because `!` swaps the two, which is how a negation stops
    /// claiming anything.
    pub(super) when_false: Vec<Fact>,
}

pub(super) type Fact = (Subject, Claim);

/// What a fact says of its subject.
#[derive(Debug, Clone)]
pub(super) enum Claim {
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
pub(super) enum Subject {
    Variable(Sigil, String),
    Path(Path),
}

impl Narrowing {
    /// One fact, learned where the condition held.
    pub(super) fn when_true(fact: Fact) -> Self {
        Narrowing {
            when_true: vec![fact],
            ..Narrowing::default()
        }
    }

    /// One fact that holds whichever way the condition went.
    pub(super) fn certain(fact: Fact) -> Self {
        Narrowing {
            certain: vec![fact],
            ..Narrowing::default()
        }
    }

    pub(super) fn swapped(self) -> Self {
        Narrowing {
            certain: self.certain,
            when_true: self.when_false,
            when_false: self.when_true,
        }
    }

    /// Two parts that are *both* evaluated — a comparison, a parenthesised
    /// list. What either says where it held holds where the whole did.
    pub(super) fn both(mut self, other: Self) -> Self {
        self.certain.extend(other.certain);
        self.when_true.extend(other.when_true);
        // Which of the two made the whole false is not known.
        self.when_false = Vec::new();
        self
    }

    /// `A && B`. B runs only where A held, so what B says — including what it
    /// says merely by running — belongs to the true side and nowhere else.
    pub(super) fn and(mut self, other: Self) -> Self {
        self.when_true.extend(other.certain);
        self.when_true.extend(other.when_true);
        self.when_false = Vec::new();
        self
    }

    /// `A || B`. The whole may hold because A did, so neither part's fact is
    /// one the true side can claim; B runs only where A failed.
    pub(super) fn or(mut self, other: Self) -> Self {
        self.when_true = Vec::new();
        self.when_false.extend(other.certain);
        self.when_false.extend(other.when_false);
        self
    }

    pub(super) fn apply_true(&self, env: &mut Env) {
        for (subject, claim) in self.certain.iter().chain(&self.when_true) {
            env.narrow(subject, claim);
        }
    }

    pub(super) fn apply_false(&self, env: &mut Env) {
        for (subject, claim) in self.certain.iter().chain(&self.when_false) {
            env.narrow(subject, claim);
        }
    }
}

/// Read a condition for what it says (`docs/types.md`, NARROW).
pub(super) fn narrowing(env: &Env, node: &SyntaxNode) -> Narrowing {
    read(env, node, true)
}

/// What `node` says, where `tested` is whether its own truth is what decides
/// the condition — the condition itself, or a part of it reached through `!`,
/// a logical operator or parentheses — rather than an operand of something
/// that computes a value from it. `@$a == 0` holds of an empty array.
fn read(env: &Env, node: &SyntaxNode, tested: bool) -> Narrowing {
    match node.node_kind() {
        // `if (@$a)`: the array has elements, so its first and its last are
        // there (`docs/types.md`, NARROW-9f).
        NodeKind::DEREF_EXPR | NodeKind::BLOCK_DEREF_EXPR | NodeKind::POSTFIX_DEREF_EXPR
            if tested && array_of(node).is_some() =>
        {
            let mut found = node
                .children()
                .map(|child| read(env, &child, false))
                .fold(Narrowing::default(), Narrowing::both);
            let root = array_of(node).expect("checked by the guard");
            for index in [0, -1] {
                let subject = Subject::Path(Path {
                    root: root.clone(),
                    steps: vec![PathStep::Index(index)],
                });
                let narrowed = env.get_subject(&subject, || Type::Defined).without_undef();
                found.when_true.push((subject, Claim::Is(narrowed)));
            }
            found
        }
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
                .map_or_else(Narrowing::default, |child| {
                    read(env, &child, tested && negated)
                });
            if negated {
                inner.swapped()
            } else {
                inner
            }
        }
        NodeKind::BINARY_EXPR => {
            let view = ast::view(node, ast::BinaryExpr::cast);
            let operator = view.operator();
            let logical = matches!(
                operator,
                Some(
                    TokenKind::LOGICAL_OR
                        | TokenKind::OR_KW
                        | TokenKind::DEFINED_OR
                        | TokenKind::XOR_KW
                        | TokenKind::LOGICAL_AND
                        | TokenKind::AND_KW
                )
            );
            let tested = tested && logical;
            let left = view
                .left()
                .map_or_else(Narrowing::default, |left| read(env, &left, tested));
            let right = view
                .right()
                .map_or_else(Narrowing::default, |right| read(env, &right, tested));
            match operator {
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
                        .map(|child| read_operand(env, &child))
                        .fold(Narrowing::default(), Narrowing::both)
                } else {
                    read_operand(env, &argument)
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
            let Some(call) = ast::MethodCallExpr::cast(node.clone()) else {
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
                .map(|child| read_operand(env, &child))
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
            // Only a wrapper around one expression passes its truth on.
            let tested = tested && node.children().nth(1).is_none();
            let mut parts = node.children().map(|child| read(env, &child, tested));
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

/// What a part of a condition that is not itself tested says.
fn read_operand(env: &Env, node: &SyntaxNode) -> Narrowing {
    read(env, node, false)
}

/// The variable `@$a`, `@{$a}` or `$a->@*` takes the elements of.
fn array_of(node: &SyntaxNode) -> Option<(Sigil, String)> {
    let array = ast::tokens(node).any(|token| {
        matches!(
            token.token_kind(),
            TokenKind::ARRAY_SIGIL | TokenKind::POSTFIX_DEREF_ARRAY
        )
    });
    let mut children = node.children();
    let variable = Variable::cast(children.next()?)?;
    let only = children.next().is_none();
    (array && only && variable.sigil() == Sigil::Scalar)
        .then(|| Some((Sigil::Scalar, variable.name()?)))
        .flatten()
}

/// The one expression a block holds, or `None` where it holds anything else.
///
/// What `grep { ... }` tests. A block of several statements has a value — its
/// last — but reading only that as a narrowing would claim the earlier ones
/// said nothing, and one of them may well be what decides the answer.
pub(super) fn block_condition(block: &SyntaxNode) -> Option<SyntaxNode> {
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
pub(super) fn modifier_runs_where_held(
    statement: &SyntaxNode,
    modifier: &SyntaxNode,
) -> Option<bool> {
    let keyword = ast::tokens(modifier).next()?.token_kind();
    let looped = matches!(keyword, TokenKind::WHILE_KW | TokenKind::UNTIL_KW);
    if looped
        && statement_body(statement).is_some_and(|body| {
            matches!(
                body.node_kind(),
                NodeKind::DO_BLOCK_EXPR | NodeKind::BLOCK_EXPR
            )
        })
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
pub(super) fn statement_body(statement: &SyntaxNode) -> Option<SyntaxNode> {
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
pub(super) fn defined_fact(env: &Env, node: &SyntaxNode) -> Option<Fact> {
    let subject = subject_of(node)?;
    let narrowed = env.get_subject(&subject, || Type::Defined).without_undef();
    Some((subject, Claim::Is(narrowed)))
}

/// The variable or the path a node names.
pub(super) fn subject_of(node: &SyntaxNode) -> Option<Subject> {
    if let Some(variable) = Variable::cast(node.clone()) {
        return Some(Subject::Variable(variable.sigil(), variable.name()?));
    }
    Path::of(node).map(Subject::Path)
}
