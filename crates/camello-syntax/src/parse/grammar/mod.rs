//! The grammar.

pub(crate) mod builtins;
mod expr;
pub(crate) mod precedence;
mod primary;

use crate::lang::{NodeKind, TokenKind, T};
use crate::parse::{Parser, Recovery};

/// The keywords that open a variable declaration.
const DECLARATORS: &[TokenKind] = &[T!["my"], T!["our"], T!["state"], T!["local"]];

pub(super) fn root(parser: &mut Parser<'_>) {
    while !parser.at_end() {
        statement(parser);
    }
}

/// One statement. Every arm produces a closed statement node — there is no
/// generic `STMT` wrapper, so nothing is "sometimes wrapped" (the parser contract).
fn statement(parser: &mut Parser<'_>) {
    parser.expect_term();
    let Some(kind) = parser.current() else { return };

    // `default => 1;` is an expression whose first element happens to be a
    // keyword, not the `default` block of a `given`.
    if kind.is_keyword() && quoted_bareword(parser) {
        expr_stmt(parser);
        return;
    }

    match kind {
        T![";"] => {
            let marker = parser.start();
            parser.bump();
            parser.complete(marker, NodeKind::EMPTY_STMT);
        }
        TokenKind::POD_CONTENT => {
            let marker = parser.start();
            parser.bump();
            parser.complete(marker, NodeKind::POD);
        }
        // The whole declaration arrived as one run from the lexer; there is
        // nothing to parse inside it, only somewhere to put it.
        T!["format"] => {
            let marker = parser.start();
            parser.bump();
            if parser.at(TokenKind::RAW_CONTENT) {
                parser.bump();
            }
            if parser.at(TokenKind::FORMAT_CONTENT) {
                parser.bump();
            }
            parser.complete(marker, NodeKind::FORMAT_DECL);
        }
        T!["__END__"] | T!["__DATA__"] => {
            let marker = parser.start();
            parser.bump();
            if parser.at(TokenKind::DATA_CONTENT) {
                parser.bump();
            }
            parser.complete(marker, NodeKind::DATA_SECTION);
        }
        // `sub` at statement level names a subroutine only when a name follows.
        // An anonymous sub may put a signature/prototype or attributes before
        // its body (`sub () {}` and `sub :lvalue {}`), so looking only for an
        // immediately following `{` misclassifies both. `is_name_like` still
        // lets `sub tr {}` and `sub s {}` work; `name()` rescans those keywords
        // as names once this arm has established the declaration shape.
        T!["sub"] if sub_name_follows(parser, 1) => sub_def(parser),
        // Every other `sub` begins an anonymous-subroutine expression. Keep this
        // ahead of the generic label arm: `sub :lvalue {}` has a colon, but the
        // `sub` keyword is not a label.
        T!["sub"] => expr_stmt(parser),
        // `my sub NAME { ... }` — a lexically scoped named subroutine
        // (perlsub). What follows the declaration keyword is a subroutine, not
        // the variable the declaration rule would look for.
        T!["my"] | T!["our"] | T!["state"]
            if parser.nth_at(1, T!["sub"]) && !parser.nth_at(2, T!["{"]) =>
        {
            sub_def(parser);
        }
        T!["package"] => package_stmt(parser),
        // `class Foo;` and `class Foo { ... }` have `package`'s shape exactly,
        // and `method NAME ...` has `sub`'s. Which keyword opened it is a token
        // of the node, the way a loop keeps its `while` or its `for`, so
        // neither needs a node kind of its own. The guard is what leaves
        // `class(...)` and `method(...)` the calls they are.
        T!["class"] if parser.nth(1).is_some_and(is_name_like) => package_stmt(parser),
        T!["method"] if parser.nth(1).is_some_and(is_name_like) => sub_def(parser),
        T!["use"] => use_stmt(parser, NodeKind::USE_STMT),
        T!["no"] => use_stmt(parser, NodeKind::NO_STMT),
        T!["if"] | T!["unless"] => if_stmt(parser),
        T!["while"] | T!["until"] | T!["for"] | T!["foreach"] => loop_stmt(parser),
        T!["try"] if parser.nth_at(1, T!["{"]) => try_stmt(parser),
        T!["given"] => given_stmt(parser),
        T!["when"] if parser.nth_at(1, T!["("]) => when_clause(parser, NodeKind::WHEN_CLAUSE),
        T!["default"] if parser.nth_at(1, T!["{"]) => when_clause(parser, NodeKind::DEFAULT_CLAUSE),
        T!["BEGIN"] | T!["END"] | T!["INIT"] | T!["CHECK"] | T!["UNITCHECK"]
            if parser.nth_at(1, T!["{"]) =>
        {
            phase_block(parser);
        }
        // `ADJUST { ... }` runs as each instance of a `class` is built, a
        // phase of the object the way `BEGIN` is one of the file. It is a
        // keyword only inside a class, so it stays a name for the lexer.
        TokenKind::IDENT
            if parser.nth_at(1, T!["{"]) && parser.current_text() == Some("ADJUST") =>
        {
            phase_block(parser);
        }
        // `AUTOLOAD { ... }` and `DESTROY { ... }` define a subroutine without
        // the `sub` (perlsub; `B::Deparse` prints both back with it). Devel
        // ::Symdump writes the first, and without this it read as a call taking
        // a block — which then took the statement after it as its argument.
        // No other name does this: `FOO { ... }` is an indirect method call.
        TokenKind::IDENT
            if parser.nth_at(1, T!["{"])
                && matches!(parser.current_text(), Some("AUTOLOAD" | "DESTROY")) =>
        {
            let marker = parser.start();
            name(parser, NodeKind::SUB_NAME);
            subroutine_tail(parser, false);
            parser.complete(marker, NodeKind::SUB_DEF);
        }
        // A `{` opening a statement is a block — unless a `key =>` pair opens
        // it, which is what perl reads as an anonymous hash and from the same
        // three tokens (toke.c calls the lookahead a hack for disambiguating a
        // pair of curlies, and perlref says the guess is there). A hash written
        // as the last expression of a subroutine is the common case, and read
        // as a block its pairs were a wrapped expression statement, indented a
        // level under the first of them.
        T!["{"] if opens_a_pair(parser) => expr_stmt(parser),
        T!["{"] => {
            let checkpoint = parser.checkpoint();
            let marker = parser.start();
            block(parser);

            // A `{` opening a statement is a block — unless an arrow follows the
            // matching `}`, which nothing that is a block can be followed by. A
            // dispatch table written as the last expression of a subroutine is
            // the common case. Deciding it by parsing and reconsidering, rather
            // than by scanning ahead for the closing brace, is the same shape as
            // `try { ... }->method()` (the parser contract).
            if parser.at(T!["->"]) {
                parser.abandon(marker);
                parser.rollback(checkpoint);
                expr_stmt(parser);
                return;
            }

            parser.complete(marker, NodeKind::BLOCK_STMT);
        }
        // A label is any name followed by a single `:`, and a keyword spells one
        // as readily as an identifier: `CHECK: { ... }` in Badger, `return:` as
        // a goto target in Hash::Merge. The quote-like operators cannot reach
        // here — `s:a:b:` arrives from the lexer as one run, not `s` and a `:`.
        kind if is_name_like(kind) && parser.nth_at(1, T![":"]) && !parser.nth_at(2, T![":"]) => {
            labeled_stmt(parser);
        }
        // `async sub NAME { ... }` — a definition introduced by a word some
        // parser plugin added. `Future::AsyncAwait` spells it `async`; without
        // the plugin the shape is the only evidence there is, so the shape is
        // what this matches, and it is the same one `my sub NAME` has.
        // `on_error sub { ... };` stays the call it is: the name after `sub` is
        // what tells a definition from an anonymous subroutine being passed.
        TokenKind::IDENT
            if parser.nth_at(1, T!["sub"]) && parser.nth(2).is_some_and(is_name_like) =>
        {
            sub_def(parser);
        }
        _ => expr_stmt(parser),
    }
}

/// Whether a name can be read after the tokens introducing a subroutine.
///
/// This is deliberately speculative instead of ordinary lookahead. In term
/// position, a legal name such as `tr` starts a quote-like run and may collapse
/// into one unterminated token before the parser gets to decide that this is a
/// name position. `bump_name` asks the lexer the right question, and rollback
/// removes the trial token and event.
fn sub_name_follows(parser: &mut Parser<'_>, introducers: usize) -> bool {
    let checkpoint = parser.checkpoint();
    for _ in 0..introducers {
        parser.bump();
    }
    let found = parser.bump_name();
    parser.rollback(checkpoint);
    found
}

/// An expression statement, plus any postfix modifier and the terminating `;`.
fn expr_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    let declaration = parser.at_any(DECLARATORS)
        || (parser.at(T!["field"]) && parser.nth(1).is_some_and(TokenKind::is_sigil));

    let before = parser.checkpoint();
    let list = parser.start();
    expr::list_contents(parser, &[]);
    parser.complete(list, NodeKind::LIST_EXPR);

    if parser.checkpoint_is_unmoved(before) {
        // Nothing was consumed; without this the outer loop would spin.
        parser.abandon(marker);
        parser.error_and_bump("expected a statement");
        return;
    }

    stmt_modifier(parser);
    semicolon(parser);

    let node = if declaration {
        NodeKind::VAR_DECL_STMT
    } else {
        NodeKind::EXPR_STMT
    };
    parser.complete(marker, node);
}

/// `... if $x`, `... for @xs`.
fn stmt_modifier(parser: &mut Parser<'_>) {
    if !parser.current().is_some_and(TokenKind::is_stmt_modifier) || quoted_bareword(parser) {
        return;
    }
    let marker = parser.start();
    parser.bump();
    parser.expect_term();
    let list = parser.start();
    expr::list_contents(parser, &[]);
    parser.complete(list, NodeKind::LIST_EXPR);
    parser.complete(marker, NodeKind::STMT_MODIFIER);
}

/// Consume the statement terminator, recovering to one if it is missing.
///
/// The old parser reported the missing `;` and then swallowed the next
/// statement's first token as an `ERROR`, which is how `use A use X;` lost its
/// second `use` (the parser contract).
fn semicolon(parser: &mut Parser<'_>) {
    if parser.at(T![";"]) {
        parser.bump();
        return;
    }
    // A final statement may omit its semicolon — and `__END__` ends the program
    // text as surely as the file does (perldata), which is what `1` on the line
    // above one is relying on.
    if parser.at_end() || parser.at_any(&[T!["}"], T!["__END__"], T!["__DATA__"]]) {
        return;
    }
    parser.error("expected `;` at the end of the statement");
    parser.recover(Recovery::Statement);
    if parser.at(T![";"]) {
        parser.bump();
    }
}

/// A block, from `{` to `}`.
///
/// One implementation, where the old parser had three (the parser contract).
pub(crate) fn block(parser: &mut Parser<'_>) {
    let marker = parser.start();
    parser.expect_term();
    if !parser.expect(T!["{"]) {
        parser.complete(marker, NodeKind::BLOCK);
        return;
    }

    while !parser.at_end() && !parser.at(T!["}"]) {
        let before = parser.checkpoint();
        statement(parser);
        if parser.checkpoint_is_unmoved(before) {
            parser.error_and_bump("expected a statement");
        }
    }

    parser.expect(T!["}"]);
    parser.expect_operator();
    parser.complete(marker, NodeKind::BLOCK);
}

/// A name, coercing a keyword into an identifier where the grammar wants one.
///
/// `sub if {}`, `package tr;` and `$h{default}` are all legal Perl. The old
/// parser forced the coercion in eight separate places; here there is one
/// (the parser contract).
pub(crate) fn name(parser: &mut Parser<'_>, node: NodeKind) {
    let marker = parser.start();
    if !parser.bump_name() {
        if parser.current().is_some_and(is_name_like) {
            parser.bump_any();
        } else {
            parser.error("expected a name");
        }
    }
    parser.complete(marker, node);
}

/// Does a `key => ...` pair open the braces the parser is on?
///
/// Three tokens of lookahead — the brace, a one-token key, and the `=>` —
/// which is bounded and so allowed (the parser contract). It is also as far as
/// perl looks, so `{ $k => 1 }` is a block to both: a key spelled with a sigil
/// is one neither of them sees.
fn opens_a_pair(parser: &mut Parser<'_>) -> bool {
    let key = parser.nth(1).is_some_and(|kind| {
        matches!(
            kind,
            TokenKind::IDENT | TokenKind::STRING | TokenKind::NUMBER
        ) || kind.is_keyword()
    });
    key && parser.nth_at(2, T!["=>"])
}

fn is_name_like(kind: TokenKind) -> bool {
    kind == TokenKind::IDENT || kind.is_keyword()
}

/// Is the token here a bareword that the `=>` after it quotes?
///
/// `=>` quotes the bareword to its left (perlop, "Comma Operator"), so
/// `state => 'ready'` and `sub => $id` hold strings whatever the word means
/// elsewhere. Every rule that would otherwise claim the keyword — the statement
/// dispatch, the declaration and anonymous-subroutine terms, the postfix
/// modifiers — asks this first, so the quoting rule is written down once rather
/// than once per keyword (the parser contract).
pub(crate) fn quoted_bareword(parser: &mut Parser<'_>) -> bool {
    parser.current().is_some_and(is_name_like) && parser.nth_at(1, T!["=>"])
}

// ===== Declarations =====

fn sub_def(parser: &mut Parser<'_>) {
    let marker = parser.start();
    // Three spellings, one definition: `sub f`, a word in front of it
    // (`my sub f`, `async sub f`), and a word in place of it (`method f`).
    if !parser.at(T!["sub"]) {
        parser.bump();
        parser.expect_term();
    }
    if parser.at(T!["sub"]) {
        parser.bump();
    }
    name(parser, NodeKind::SUB_NAME);
    subroutine_tail(parser, true);
    parser.complete(marker, NodeKind::SUB_DEF);
}

/// Everything after a subroutine's name: prototype or signature, attributes,
/// and either a body or a `;`.
pub(crate) fn subroutine_tail(parser: &mut Parser<'_>, allow_forward_declaration: bool) {
    parser.expect_term();

    if parser.at(T!["("]) {
        signature_or_prototype(parser);
    }

    attribute_list(parser, true);

    parser.expect_term();
    if parser.at(T!["{"]) {
        block(parser);
        return;
    }
    if allow_forward_declaration && parser.at(T![";"]) {
        parser.bump();
        return;
    }
    parser.error_recover("expected a subroutine body", Recovery::Statement);
}

/// `sub f($x, $y)` is a signature; `sub f($$)` is a prototype.
///
/// Try the signature; if it does not parse, take the whole group as raw text.
/// The old parser ran a hand-written mini-parser over the characters to decide
/// in advance, which is what rejected the legal prototypes `(_)` and `(+)` (D6).
fn signature_or_prototype(parser: &mut Parser<'_>) {
    let checkpoint = parser.checkpoint();
    let errors_before = parser.diagnostic_count();

    let marker = parser.start();
    parser.bump();
    parser.expect_term();

    // The parameters go in a list of their own, so a signature has the shape
    // every other bracketed list has — `( LIST_EXPR )` — and the formatter's
    // one rule for brackets reaches it (docs/formatting.md INDENT-2). Held as
    // direct children of the signature they were out of that rule's reach, and
    // a signature the writer opened on a line of its own came back hung under
    // the subroutine's name.
    let list = parser.start();
    let mut ok = true;
    while !parser.at_end() && !parser.at(T![")"]) {
        // A signature parameter is a sigil and a name. `$1` is a perfectly good
        // variable but not a parameter, so this is where `sub f($1)` stops being
        // a signature and becomes a candidate prototype.
        if !parser.current().is_some_and(TokenKind::is_sigil) {
            ok = false;
            break;
        }

        // A placeholder parameter is a bare sigil holding a slot: `sub f($,@,%)`.
        // The scanner reads `$,` as the output field separator variable, which is
        // also real Perl, so only the grammar can say which is meant.
        // Written with a space (`$ = 1`, `$ , `) the sigil stands alone; written
        // without one the scanner has already glued it to a punctuation
        // variable, so both spellings have to be recognised.
        let placeholder = matches!(parser.raw_after_sigil(), Some("," | ")" | "="))
            || (parser.nth_at(1, T![","])
                || parser.nth_at(1, T![")"])
                || parser.nth(1).is_some_and(TokenKind::is_assignment_op));

        let param = parser.start();
        if placeholder {
            parser.bump_sigil();
        } else if parser.nth_at(1, TokenKind::IDENT) {
            primary::variable(parser);
        } else {
            parser.abandon(param);
            ok = false;
            break;
        }
        if parser.at(T!["="]) || parser.at(T!["//="]) || parser.at(T!["||="]) {
            let default = parser.start();
            parser.bump();
            parser.expect_term();
            if expr::expr_assignment(parser).is_none() {
                ok = false;
            }
            parser.complete(default, NodeKind::SIGNATURE_DEFAULT);
        }
        parser.complete(param, NodeKind::SIGNATURE_PARAM);

        if parser.at(T![","]) {
            parser.bump();
            parser.expect_term();
            continue;
        }
        break;
    }

    if ok && parser.at(T![")"]) && parser.diagnostic_count() == errors_before {
        parser.complete(list, NodeKind::LIST_EXPR);
        parser.bump();
        parser.expect_operator();
        parser.complete(marker, NodeKind::SUB_SIGNATURE);
        return;
    }

    parser.abandon(list);
    parser.abandon(marker);
    parser.rollback(checkpoint);

    // Not a signature. It is a prototype if it reads like one; otherwise it is
    // neither, and saying so once is better than reporting each token of it.
    let marker = parser.start();
    let Some(body) = parser.raw_paren_body() else {
        parser.abandon(marker);
        parser.error_recover("expected a signature or prototype", Recovery::Statement);
        return;
    };
    if !is_prototype(body) {
        parser.error("this is neither a valid signature nor a valid prototype");
    }
    parser.bump_raw_parens();
    parser.expect_operator();
    parser.complete(marker, NodeKind::SUB_PROTOTYPE);
}

/// The characters perl allows in a prototype (`perlsub`).
///
/// `_` and `+` are in the set; the old parser's hand-written mini-parser left
/// them out, which is bug D6.
fn is_prototype(body: &str) -> bool {
    body.chars().all(|ch| {
        matches!(
            ch,
            '\\' | '$' | '@' | '%' | '&' | '*' | ';' | '[' | ']' | '+' | '_'
        ) || ch.is_whitespace()
    })
}

/// The attributes of a subroutine or a declared variable, as a whole.
///
/// One colon introduces the list and the rest are optional: `sub f : Bar Baz`,
/// `sub f : Bar : Baz` and `sub f :Bar:Baz` are the same three attributes
/// (perlsub, "Subroutine Attributes").
///
/// How much of what follows is an attribute depends on what else could be
/// there. A subroutine's attributes are followed only by a body or a `;`, so any
/// word is an attribute and a colon with nothing after it still opens a list —
/// `sub f : lvalue method {}` and `sub f : {}`. A declaration's are followed by
/// whatever the expression goes on to do: a statement modifier in `our $x
/// :shared if $cond`, and the other arm of a ternary in `$c ? my $buf :
/// $self->{rbuf}`. So there, a colon is an attribute list only when a name
/// follows it, and only an identifier continues one.
pub(crate) fn attribute_list(parser: &mut Parser<'_>, subroutine: bool) {
    if !parser.at(T![":"]) {
        return;
    }
    if !subroutine && !parser.nth_at(1, TokenKind::IDENT) {
        return;
    }
    let continues = |parser: &mut Parser<'_>| match parser.current() {
        Some(T![":"]) => true,
        Some(TokenKind::IDENT) => true,
        Some(kind) => subroutine && is_name_like(kind),
        None => false,
    };
    while continues(parser) {
        attribute(parser);
    }
}

fn attribute(parser: &mut Parser<'_>) {
    let marker = parser.start();
    if parser.at(T![":"]) {
        parser.bump();
        parser.expect_operator();
    }
    // `sub f : { ... }` — perl accepts an attribute list that is only its
    // colon, and a codebase that writes `sub f : Tests` everywhere acquires one
    // of these by a dropped word.
    if !parser.current().is_some_and(is_name_like) {
        parser.expect_term();
        parser.complete(marker, NodeKind::ATTR);
        return;
    }
    name(parser, NodeKind::SUB_NAME);
    if parser.at(T!["("]) {
        let args = parser.start();
        if parser.bump_raw_parens() {
            parser.complete(args, NodeKind::ATTR_ARGS);
        } else {
            parser.abandon(args);
        }
    }
    parser.expect_term();
    parser.complete(marker, NodeKind::ATTR);
}

fn package_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    parser.bump();
    parser.expect_operator();
    name(parser, NodeKind::SUB_NAME);
    parser.expect_term();
    if parser.at(TokenKind::VERSION) || parser.at(TokenKind::NUMBER) {
        parser.bump();
    }
    if parser.at(T!["{"]) {
        block(parser);
    } else {
        semicolon(parser);
    }
    parser.complete(marker, NodeKind::PACKAGE_STMT);
}

fn use_stmt(parser: &mut Parser<'_>, node: NodeKind) {
    let marker = parser.start();
    parser.bump();
    parser.expect_operator();
    if parser.current().is_some_and(is_name_like) {
        name(parser, NodeKind::SUB_NAME);
        parser.expect_term();
        // `use Module VERSION LIST`: the version sits between the module and its
        // import list and is not part of it. Reading it as the list's first
        // element leaves the real list unconsumed, and `use Exporter 5.57
        // qw( import );` recovers into an ERROR node holding the `qw` run — at
        // which point the formatter no longer recognises it as a quote-like
        // operator and starts spacing out its delimiters.
        if parser.at(TokenKind::VERSION) || parser.at(TokenKind::NUMBER) {
            parser.bump();
        }
    } else if parser.at(TokenKind::VERSION) || parser.at(TokenKind::NUMBER) {
        parser.bump();
    }
    parser.expect_term();

    if !parser.at(T![";"]) && parser.current().is_some_and(TokenKind::can_start_term) {
        let list = parser.start();
        expr::list_contents(parser, &[]);
        parser.complete(list, NodeKind::LIST_EXPR);
    }
    semicolon(parser);
    parser.complete(marker, node);
}

// ===== Control flow =====

fn if_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    parser.bump();
    condition(parser);
    block(parser);

    loop {
        parser.expect_term();
        if parser.at(T!["elsif"]) {
            let clause = parser.start();
            parser.bump();
            condition(parser);
            block(parser);
            parser.complete(clause, NodeKind::ELSIF_CLAUSE);
            continue;
        }
        if parser.at(T!["else"]) {
            let clause = parser.start();
            parser.bump();
            block(parser);
            parser.complete(clause, NodeKind::ELSE_CLAUSE);
        }
        break;
    }

    parser.complete(marker, NodeKind::IF_STMT);
}

/// The parenthesised part of a control structure.
///
/// Wrapped in `PAREN_EXPR` like any other parenthesised list, so the formatter
/// has one rule for "a bracketed group" rather than a separate case for
/// conditions (the formatter contract).
fn condition(parser: &mut Parser<'_>) {
    parser.expect_term();
    if !parser.at(T!["("]) {
        parser.error("expected `(`");
        parser.recover(Recovery::Statement);
        return;
    }

    let marker = parser.start();
    parser.bump();
    parser.expect_term();
    expr::bracketed_list(parser, T![")"]);
    parser.complete(marker, NodeKind::PAREN_EXPR);
    parser.expect_term();
}

/// `while`, `until`, `for`, `foreach` — one node kind, since the formatter and
/// any future lint want "a loop", not four near-identical shapes.
fn loop_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    let is_for = parser.at_any(&[T!["for"], T!["foreach"]]);
    parser.bump();
    parser.expect_term();

    if is_for {
        for_header(parser);
    } else {
        condition(parser);
    }

    block(parser);
    continue_clause(parser);
    parser.complete(marker, NodeKind::LOOP_STMT);
}

/// `while (...) { ... } continue { ... }` — the block perl runs at the end of
/// every iteration, `next` included (perlsyn).
///
/// Without a rule of its own the word reads as a call taking a block, and a call
/// takes a list after it: Badger::Exporter's `continue` swallowed the statement
/// that followed the loop.
fn continue_clause(parser: &mut Parser<'_>) {
    parser.expect_term();
    if !(parser.at(T!["continue"]) && parser.nth_at(1, T!["{"])) {
        return;
    }
    let clause = parser.start();
    parser.bump();
    block(parser);
    parser.complete(clause, NodeKind::CONTINUE_CLAUSE);
}

/// Both `for (init; test; step)` and `for my $x (@xs)`.
fn for_header(parser: &mut Parser<'_>) {
    // `for my $x (...)` / `for $x (...)`
    if parser.at_any(DECLARATORS)
        || (parser.current().is_some_and(TokenKind::is_sigil) && !parser.at(T!["("]))
    {
        let header = parser.start();
        if parser.at_any(DECLARATORS) {
            // The same builder as any other declaration, so `for my $x` and
            // `my $x` have the same internal shape (the parser contract).
            primary::var_decl(parser);
        } else {
            primary::variable(parser);
        }
        parser.expect_term();
        condition(parser);
        parser.complete(header, NodeKind::FOREACH_HEADER);
        return;
    }

    if !parser.at(T!["("]) {
        parser.error_recover("expected `(` after `for`", Recovery::Statement);
        return;
    }

    // Distinguish the C-style header by its semicolons.
    let checkpoint = parser.checkpoint();
    let header = parser.start();
    parser.bump();
    parser.expect_term();

    let first = parser.start();
    expr::list_contents(parser, &[T![")"], T![";"]]);
    parser.complete(first, NodeKind::LIST_EXPR);

    if !parser.at(T![";"]) {
        parser.abandon(header);
        parser.rollback(checkpoint);
        let header = parser.start();
        condition(parser);
        parser.complete(header, NodeKind::FOREACH_HEADER);
        return;
    }

    for _ in 0..2 {
        parser.expect(T![";"]);
        parser.expect_term();
        let part = parser.start();
        expr::list_contents(parser, &[T![")"], T![";"]]);
        parser.complete(part, NodeKind::LIST_EXPR);
    }

    parser.expect_closing(T![")"]);
    parser.expect_term();
    parser.complete(header, NodeKind::C_STYLE_LOOP_HEADER);
}

fn try_stmt(parser: &mut Parser<'_>) {
    let checkpoint = parser.checkpoint();
    let marker = parser.start();
    parser.bump();
    try_tail(parser);
    parser.expect_term();

    // `try { ... }->method();` is an expression that happens to start with a
    // `try`. Rather than deciding in advance which it is, parse the statement
    // form and reconsider if something follows that only an expression can
    // continue with (the parser contract).
    // A statement modifier is the other continuation only an expression has:
    // perl's `try` statement takes none, so `try { ... } if $x` is a call to a
    // function named `try` (Try::Tiny) with a modifier on it.
    //
    // `try { ... }\nif ($x) { ... }` is two statements and reads the same for
    // two tokens, so this is settled by taking the modifier reading and undoing
    // it rather than by guessing (the parser contract). A modifier runs to the
    // end of the statement and reads cleanly; the `if` of a statement leaves its
    // block where only a subscript could go, and says so — `(1) { bar() }` is
    // the diagnostic about a hash subscript needing a `->`.
    if parser.at_any(&[T!["->"], T!["?"]])
        || parser
            .current()
            .is_some_and(|kind| super::grammar::precedence::infix_op(kind).is_some())
        || a_modifier_follows(parser)
    {
        parser.abandon(marker);
        parser.rollback(checkpoint);
        expr_stmt(parser);
        return;
    }

    if parser.at(T![";"]) {
        parser.bump();
    }
    parser.complete(marker, NodeKind::TRY_STMT);
}

/// Is what follows a modifier on this statement, rather than a statement of its
/// own that happens to begin with the same word?
///
/// Taken and undone rather than guessed (the parser contract). A modifier runs
/// to the end of the statement and reads cleanly; the `if` of a statement leaves
/// its block where only a subscript could go and says so — `(1) { bar() }` is
/// the diagnostic about a hash subscript needing a `->`.
fn a_modifier_follows(parser: &mut Parser<'_>) -> bool {
    if !parser.current().is_some_and(TokenKind::is_stmt_modifier) || quoted_bareword(parser) {
        return false;
    }
    let probe = parser.checkpoint();
    let before = parser.diagnostic_count();
    stmt_modifier(parser);
    let reads_as_one = parser.diagnostic_count() == before
        && (parser.at_end() || parser.at_any(&[T![";"], T!["}"], T!["__END__"], T!["__DATA__"]]));
    parser.rollback(probe);
    reads_as_one
}

/// The block and handlers of a `try`, shared between statement and expression
/// position.
///
/// `my $x = try { ... } catch { ... };` is the same construct in a different
/// slot; giving it one parser keeps it one shape in the tree.
pub(crate) fn try_tail(parser: &mut Parser<'_>) {
    block(parser);

    parser.expect_term();
    if parser.at(T!["catch"]) {
        let clause = parser.start();
        parser.bump();
        parser.expect_term();
        if parser.at(T!["("]) {
            let param = parser.start();
            parser.bump();
            parser.expect_term();
            if parser.current().is_some_and(TokenKind::is_sigil) {
                primary::variable(parser);
            } else {
                parser.error("expected a variable to bind the caught error to");
            }
            parser.expect(T![")"]);
            parser.complete(param, NodeKind::CATCH_PARAM);
        } else if parser.current().is_some_and(is_name_like) {
            // Error/Exception::Class-style handlers spell the exception class
            // between `catch` and `with`: `catch Error::Fatal with { ... }`.
            // `with` is supplied by the module rather than being a Perl
            // keyword, so consume it as a name after checking its text.
            name(parser, NodeKind::CATCH_CLASS);
            parser.expect_term();
            if parser.current_text() == Some("with") {
                parser.bump_name();
            } else {
                parser.error("expected `with` after the exception class");
            }
        }
        block(parser);
        parser.complete(clause, NodeKind::CATCH_CLAUSE);
    }

    parser.expect_term();
    if parser.at(T!["finally"]) {
        let clause = parser.start();
        parser.bump();
        block(parser);
        parser.complete(clause, NodeKind::FINALLY_CLAUSE);
    }
}

fn given_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    parser.bump();
    condition(parser);
    block(parser);
    parser.complete(marker, NodeKind::GIVEN_STMT);
}

fn when_clause(parser: &mut Parser<'_>, node: NodeKind) {
    let marker = parser.start();
    parser.bump();
    if node == NodeKind::WHEN_CLAUSE {
        condition(parser);
    }
    block(parser);
    parser.complete(marker, node);
}

fn phase_block(parser: &mut Parser<'_>) {
    let marker = parser.start();
    parser.bump();
    block(parser);
    parser.expect_term();
    if parser.at(T![";"]) {
        parser.bump();
    }
    parser.complete(marker, NodeKind::PHASE_BLOCK);
}

fn labeled_stmt(parser: &mut Parser<'_>) {
    let marker = parser.start();
    let label = parser.start();
    // `CHECK: { ... last CHECK; }` — a label is a name, so a keyword spelling
    // one is coerced the way every other keyword-as-name is (the parser contract).
    if !parser.bump_name() {
        parser.bump_any();
    }
    parser.bump();
    parser.complete(label, NodeKind::LABEL);
    parser.expect_term();
    // A label may end a block as well as a file: `return:` is the last line of
    // `Hash::Merge::_get_behavior`, a target for a `goto` and nothing else.
    if parser.at_end() || parser.at(T!["}"]) {
        parser.complete(marker, NodeKind::LABELED_STMT);
        return;
    }
    statement(parser);
    parser.complete(marker, NodeKind::LABELED_STMT);
}
