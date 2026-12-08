//! CST → Doc (the formatter contract).
//!
//! Every layout decision is made here. In particular the flat-or-broken state of
//! each group is decided from the source, once, at the point the group is built,
//! rather than by a "does the source have a newline here" predicate at each
//! place that needs to know.

use camello_syntax::ast::{
    self, qw_words, tokens, AstNode, Block, ListExpr, SubName, Subscript, QW_WHITESPACE,
};
use rowan::TextSize;
use unicode_width::UnicodeWidthStr;

use camello_syntax::hash::OffsetMap;
use camello_syntax::lang::{
    NodeExt, NodeKind, SyntaxElement, SyntaxNode, SyntaxToken, TokenExt, TokenKind, T,
};
use camello_syntax::parse::trivia::{Trivia, TriviaMap};

use super::doc::{AnchorClass, Doc, Placement, ShapeKey};
use super::{DelimiterSpacing, FormatterOptions};

pub struct Builder<'a> {
    trivia: &'a TriviaMap,
    options: &'a FormatterOptions,
    /// How many brackets of every kind a `=>` is written inside, so that the
    /// pairs of an inner list align separately from the one containing it (the
    /// formatter contract).
    fat_comma_depth: u8,
    /// How many of those brackets are anonymous hashes.
    fat_comma_hashes: u8,
    /// Where every comment in the file starts, ascending.
    ///
    /// "Does this node contain a comment" is asked once per group and once per
    /// candidate flat block. Answering it by walking the node is a tree walk
    /// inside a tree walk; answering it by binary search over this is a
    /// comparison. Built once, in [`Self::file`].
    comment_starts: Vec<TextSize>,
    /// Where every line terminator in the file is, ascending. Same reason as
    /// `comment_starts`: "was this written across lines" is asked once per
    /// candidate flat block, and the alternative was allocating the node's whole
    /// text to search it.
    newline_starts: Vec<TextSize>,
    /// Where every heredoc marker is, and where every body's terminator is,
    /// both ascending. Used to count how many bodies a statement is still owed.
    heredoc_marker_starts: Vec<TextSize>,
    heredoc_end_starts: Vec<TextSize>,
    /// Where every token that a block's brace follows starts, ascending.
    ///
    /// "Does a block open right after this token" is asked of every token in the
    /// file, and answering it from the token walked up to the block's header and
    /// back down. It is a property of the pair, so it is read off the same pass
    /// as the rest: see [`Self::mark_positions`].
    brace_headers: Vec<TextSize>,
    /// Answers already given by [`Self::block_can_be_flat`], keyed on where the
    /// block starts. A block's answer depends on the blocks inside it, so
    /// without this the recursion re-derives every level from every level above.
    flat_blocks: OffsetMap<TextSize, bool>,
}

impl<'a> Builder<'a> {
    pub fn new(trivia: &'a TriviaMap, options: &'a FormatterOptions) -> Self {
        Self {
            trivia,
            options,
            fat_comma_depth: 0,
            fat_comma_hashes: 0,
            comment_starts: Vec::new(),
            newline_starts: Vec::new(),
            heredoc_marker_starts: Vec::new(),
            heredoc_end_starts: Vec::new(),
            brace_headers: Vec::new(),
            flat_blocks: OffsetMap::default(),
        }
    }

    pub fn file(&mut self, root: &SyntaxNode) -> Doc {
        crate::work::tick(crate::work::Work::Build);
        self.mark_positions(&root.green(), 0, None, &mut None);

        let mut parts = Vec::new();
        self.statements_into(root, &mut parts);
        parts.push(self.end_of_file_docs());
        // A file ends with exactly one newline.
        parts.push(Doc::HardLine);
        Doc::concat(parts)
    }

    /// Where the comments, the heredoc markers and the line ends are, collected
    /// in one pass before anything is built.
    ///
    /// Walked over the green tree rather than with a cursor: a cursor allocates
    /// a node of its own for every step it takes, and this step visits every
    /// token in the file to ask three questions of it. The green nodes carry no
    /// position, so the offset is carried down instead.
    fn mark_positions(
        &mut self,
        node: &rowan::GreenNodeData,
        start: u32,
        // Where the node containing this one begins and ends. A block's brace
        // belongs to the token before it only when that token was written
        // inside the block's header, which is this node's parent.
        parent: Option<(u32, u32)>,
        // The last token seen that was not trivia, wherever in the file it was.
        last_code: &mut Option<u32>,
    ) {
        let kind = node.node_kind();
        let extent = Some((start, start + u32::from(node.text_len())));
        let mut offset = start;
        for child in node.children() {
            match child {
                rowan::NodeOrToken::Node(node) => {
                    self.mark_positions(node, offset, extent, last_code);
                    offset += u32::from(node.text_len());
                }
                rowan::NodeOrToken::Token(token) => {
                    let token_kind = token.token_kind();
                    match token_kind {
                        TokenKind::COMMENT => {
                            self.comment_starts.push(TextSize::from(offset));
                        }
                        TokenKind::HEREDOC_START => {
                            self.heredoc_marker_starts.push(TextSize::from(offset));
                        }
                        TokenKind::HEREDOC_END => {
                            self.heredoc_end_starts.push(TextSize::from(offset));
                        }
                        _ => {}
                    }
                    if !token_kind.is_trivia() {
                        if kind == NodeKind::BLOCK && token_kind == T!["{"] {
                            if let (Some((from, to)), Some(code)) = (parent, *last_code) {
                                if (from..to).contains(&code) {
                                    self.brace_headers.push(TextSize::from(code));
                                }
                            }
                        }
                        *last_code = Some(offset);
                    }
                    // Most tokens hold no newline at all; the ones that do are
                    // heredoc bodies, POD and multi-line literals.
                    for (index, _) in token.text().match_indices('\n') {
                        self.newline_starts
                            .push(TextSize::from(offset + index as u32));
                    }
                    offset += u32::from(token.text_len());
                }
            }
        }
    }

    /// Is the next thing after this token the opening brace of a block this
    /// token is part of the header of?
    ///
    /// Both halves matter. The brace does not move (docs/formatting.md
    /// NEWLINE-2), so a comment written before it comes out after it — but only
    /// when the comment was written *inside the construct*: `if ($x) # why`
    /// belongs to the `if`, whereas the trailing comment of `my $x = 1;` before
    /// a bare block belongs to the statement that ended. Claiming the second
    /// moved a comment across a statement boundary and, with the comment then
    /// emitted from two places, put two of them on the brace's line.
    ///
    /// Read off [`Self::mark_positions`], which sees both halves at once: the
    /// walk this replaced climbed from the token to the block's header and back
    /// down again, once for every token in the file.
    fn brace_follows(&self, token: &SyntaxToken) -> bool {
        self.brace_headers
            .binary_search(&token.text_range().start())
            .is_ok()
    }

    /// Own-line comments written after the last statement of the file.
    ///
    /// Trivia belongs to the token that follows it (the trivia model), and here
    /// there is none; the map keeps such a run under its own name, and this is
    /// the one place it is emitted. `feature.pm` ends with
    /// `# ex: set ro ft=perl:` and lost it.
    fn end_of_file_docs(&self) -> Doc {
        trivia_docs(self.trivia.at_end())
    }

    /// Is there a comment anywhere inside this node?
    fn contains_comment(&self, node: &SyntaxNode) -> bool {
        contains(&self.comment_starts, node)
    }

    /// Was this node written across more than one line?
    fn contains_newline(&self, node: &SyntaxNode) -> bool {
        contains(&self.newline_starts, node)
    }

    /// The statements of a root or a block, plus anything sitting between them.
    ///
    /// A heredoc body is a token, not a statement: it lands wherever the line it
    /// starts on falls (the parser contract), which is between two statements. Walking
    /// only the child *nodes* would drop it.
    fn statements_into(&mut self, node: &SyntaxNode, parts: &mut Vec<Doc>) {
        // Heredoc markers whose bodies have not arrived yet. A body begins on
        // the line after the one its marker is on (the parser contract), so while any
        // are outstanding the statements have to stay on that line — putting the
        // next one on a line of its own makes it the body. In
        // `eval <<EOT; die $@ if $@;` (`URI::data`) the `die` would become the
        // first line of the string `eval` is handed.
        let mut owed = 0usize;
        // A definition's trailing blank line, held back because a `;` written on
        // its last line comes first. The definition ends at that semicolon, so
        // the blank line goes after it.
        let mut blank_line_owed = false;

        for child in node.children_with_tokens() {
            match child {
                SyntaxElement::Node(statement) => {
                    // docs/formatting.md BLANK_LINE-1: definitions and phase blocks
                    // stand apart from the code around them. The renderer drops
                    // a blank line at the start of the output and straight after
                    // an opening brace, so these are pushed unconditionally.
                    let separated = wants_surrounding_blank_lines(&statement);
                    if owed == 0 && (separated || wants_preceding_blank_line(&statement)) {
                        parts.push(Doc::BlankLine);
                    }
                    self.statement_into(&statement, parts);
                    owed += self.heredoc_markers_in(&statement);
                    // Nothing at all before a `;` that was written on this
                    // statement's line: not a line break, and not the blank line
                    // a definition asks for either, which would land between the
                    // brace and the semicolon it belongs to.
                    let hugged = owed == 0 && self.empty_statement_hugs(&statement);
                    parts.push(if owed > 0 {
                        Doc::Space
                    } else if hugged {
                        Doc::Nil
                    } else {
                        Doc::HardLine
                    });
                    if std::mem::take(&mut blank_line_owed) && statement.next_sibling().is_some() {
                        parts.push(Doc::BlankLine);
                    }
                    // A blank line here would land between the marker's line and
                    // the body, which is to say *inside* the body — and the body
                    // would gain a line on every pass.
                    if owed == 0 && separated && statement.next_sibling().is_some() {
                        if hugged {
                            blank_line_owed = true;
                        } else {
                            parts.push(Doc::BlankLine);
                        }
                    }
                }
                SyntaxElement::Token(token) if token.token_kind().is_heredoc_body() => {
                    if token.token_kind() != TokenKind::HEREDOC_CONTENT {
                        owed = owed.saturating_sub(1);
                    }
                    parts.push(self.token(&token));
                }
                SyntaxElement::Token(_) => {}
            }
        }
    }

    /// Does the next statement consist of a `;` written on this statement's own
    /// line?
    ///
    /// `package Foo { ... };` and `sub f { }` followed by a stray `;` both put a
    /// semicolon after a closing brace, and the parser reads it as an EMPTY_STMT
    /// of its own (the parser contract) — correctly, because that is what it is. On a
    /// line of its own it reads as a statement someone forgot to delete; on the
    /// brace's line it reads as what the writer wrote. Where the user put it is
    /// the only evidence of which one it is, and so it decides
    /// (docs/formatting.md POLICY-4).
    fn empty_statement_hugs(&self, statement: &SyntaxNode) -> bool {
        let Some(next) = statement.next_sibling() else {
            return false;
        };
        if next.node_kind() != NodeKind::EMPTY_STMT {
            return false;
        }
        !self.has_user_newline_between(
            &SyntaxElement::Node(statement.clone()),
            &SyntaxElement::Node(next),
        )
    }

    /// How many heredoc bodies this statement still owes to the line it is on.
    ///
    /// Markers it opened, less the bodies that landed inside it: a nested block
    /// takes its own, and counting those again would hold the enclosing block's
    /// closing brace on the same line as its last statement.
    fn heredoc_markers_in(&self, node: &SyntaxNode) -> usize {
        let count = |offsets: &[TextSize]| {
            let range = node.text_range();
            let from = offsets.partition_point(|&start| start < range.start());
            let to = offsets.partition_point(|&start| start < range.end());
            to - from
        };
        count(&self.heredoc_marker_starts).saturating_sub(count(&self.heredoc_end_starts))
    }

    /// A statement. Its comments and blank lines come from its tokens, which is
    /// where every comment in the output comes from (the formatter contract).
    fn statement_into(&mut self, node: &SyntaxNode, parts: &mut Vec<Doc>) {
        // Declared for every statement, including the ones with no shape of
        // their own: it is what ends the previous statement's declaration, and
        // the lines a statement breaks across all carry what it declared.
        parts.push(Doc::Shape(shape_key(node)));
        parts.push(self.node(node));
    }

    /// Own-line comments and blank lines attached to a token.
    ///
    /// Every comment in the output is emitted from here or from
    /// [`Self::trailing_comment`], two functions in one file, so a rule about
    /// comments has two places to be applied and no more.
    fn leading_docs(&mut self, token: &SyntaxToken) -> Doc {
        let trivia = self.trivia.of(token.text_range());
        if trivia.leading.is_empty() {
            return Doc::Nil;
        }

        // The newline that ended the previous line went to that token's
        // trailing trivia (the trivia model), so every NEWLINE here is a line the
        // user left empty. The renderer collapses runs of them to one
        // (docs/formatting.md BLANK_LINE-3).
        let mut items = trivia.leading.as_slice();
        // With one exception. A heredoc body is invisible to the parser
        // (the parser contract), so it holds no trivia of its own and the newline that
        // ended its terminator's line has no token to be trailing trivia of: it
        // arrives here, in front of whatever comes next. It is the terminator's
        // line ending, not a line the user left empty — the ones after it are.
        if follows_heredoc_body(token)
            && items
                .first()
                .is_some_and(|item| item.kind == TokenKind::NEWLINE)
        {
            items = &items[1..];
        }
        trivia_docs(items)
    }

    /// The comment sharing a line with this token.
    fn trailing_comment(&mut self, token: &SyntaxToken) -> Doc {
        let trivia = self.trivia.of(token.text_range());
        for item in &trivia.trailing {
            if item.kind == TokenKind::COMMENT {
                return Doc::Comment(item.text.clone(), Placement::Trailing);
            }
        }
        Doc::Nil
    }

    fn node(&mut self, node: &SyntaxNode) -> Doc {
        let doc = self.node_body(node);
        // A construct that owns a block written across lines is placed from the
        // line it begins on, which is not the statement's own level once the
        // user has wrapped the line (docs/formatting.md INDENT-4).
        if self.owns_a_broken_block(node) {
            Doc::rooted(doc)
        } else {
            doc
        }
    }

    /// The construct's own document, before it is rooted.
    fn node_body(&mut self, node: &SyntaxNode) -> Doc {
        match node.node_kind() {
            NodeKind::BLOCK => self.block(node),
            NodeKind::POD | NodeKind::DATA_SECTION => self.verbatim(node),
            NodeKind::FORMAT_DECL => self.format_decl(node),
            NodeKind::ERROR => error(node),
            NodeKind::ARG_LIST | NodeKind::PAREN_EXPR | NodeKind::SUB_SIGNATURE => {
                self.delimited(node, T!["("], T![")"])
            }
            // `my ($a, $b)` holds its list in parentheses like any other, and
            // the parentheses are optional — `my $x` is the same node without
            // them. Read as an ordinary sequence they seeded no break, so a
            // declaration list the writer opened on a line of its own came back
            // hung under the `my` with its `)` on the last element's line.
            NodeKind::DECL_TARGET if first_child_token(node, T!["("]).is_some() => {
                self.delimited(node, T!["("], T![")"])
            }
            NodeKind::ANON_ARRAY => self.delimited(node, T!["["], T!["]"]),
            NodeKind::ANON_HASH => self.delimited(node, T!["{"], T!["}"]),
            NodeKind::SUBSCRIPT => self.sequence(node),
            NodeKind::BLOCK_DEREF_EXPR => self.deref_block(node),
            NodeKind::LIST_CALL_EXPR => self.list_call(node),
            NodeKind::QW_EXPR => self.qw(node),
            kind if is_quote_like_node(kind) => self.quote_like(node),
            _ => self.sequence(node),
        }
    }

    /// The default: children in order, with spacing decided pairwise but with
    /// the parent node in hand, and user newlines preserved.
    fn sequence(&mut self, node: &SyntaxNode) -> Doc {
        self.sequence_with(node, Self::node)
    }

    /// [`Self::sequence`], with each child node's document made by `child_doc`.
    fn sequence_with(
        &mut self,
        node: &SyntaxNode,
        mut child_doc: impl FnMut(&mut Self, &SyntaxNode) -> Doc,
    ) -> Doc {
        let parent = Some(node.node_kind());
        let mut parts = Vec::new();
        let mut previous: Option<SyntaxElement> = None;

        for child in code_children(node) {
            if let Some(previous) = &previous {
                parts.extend(self.separator(previous, &child, parent));
            }

            match &child {
                SyntaxElement::Node(child) => parts.push(child_doc(self, child)),
                SyntaxElement::Token(token) => parts.push(self.token(token)),
            }
            previous = Some(child);
        }

        Doc::concat(parts)
    }

    /// `@{ ... }` — a sigil and a brace pair around one expression.
    ///
    /// Not a `delimited` group: that one puts its contents through the list
    /// rules and drops the tokens those do not account for, and here the sigil
    /// and the caret of `${^MATCH}` are exactly such tokens. What is shared is
    /// the shape a group takes when the user wrote a newline after the opening
    /// brace (docs/formatting.md INDENT-2): the contents take one level and the
    /// closing brace comes back to where the construct started. Left to the
    /// ordinary sequence rules both were continuation lines, and `@{\n
    /// $self->list\n}` closed one level in from the `@` that opened it.
    fn deref_block(&mut self, node: &SyntaxNode) -> Doc {
        let children: Vec<SyntaxElement> = code_children(node).collect();
        let brace = |child: &SyntaxElement, kind: TokenKind| {
            child
                .as_token()
                .is_some_and(|token| token.token_kind() == kind)
        };
        let opening = children.iter().position(|child| brace(child, T!["{"]));
        let closing = children.iter().rposition(|child| brace(child, T!["}"]));
        let (Some(opening), Some(closing)) = (opening, closing) else {
            return self.sequence(node);
        };
        let broken = self.contains_comment(node)
            || children[opening]
                .as_token()
                .is_some_and(|token| self.newline_follows(token));
        if !broken || opening + 1 >= closing {
            return self.sequence(node);
        }

        let parent = Some(node.node_kind());
        let mut parts = Vec::new();
        let mut body = Vec::new();
        let mut previous: Option<&SyntaxElement> = None;
        for (index, child) in children.iter().enumerate() {
            // The closing brace comes back to the level the construct began at,
            // but a comment written before it was written inside and stays with
            // the contents.
            let (written_inside, doc) = match child {
                SyntaxElement::Node(child) => (Doc::Nil, self.node(child)),
                SyntaxElement::Token(token) if index == closing => self.closing_delimiter(token),
                SyntaxElement::Token(token) => (Doc::Nil, self.token(token)),
            };
            // Against a brace the group's own line break is the separator; what
            // the user wrote there is the shape, not spacing.
            let separator = match previous {
                Some(_) if index == opening + 1 || index == closing => Vec::new(),
                Some(previous) => self.separator(previous, child, parent),
                None => Vec::new(),
            };
            if index == closing {
                body.push(written_inside);
                parts.push(Doc::indent(Doc::concat(
                    std::iter::once(Doc::HardLine)
                        .chain(body.drain(..))
                        .collect(),
                )));
                parts.push(Doc::HardLine);
            }
            let sink = if index > opening && index < closing {
                &mut body
            } else {
                &mut parts
            };
            sink.extend(separator);
            sink.push(doc);
            previous = Some(child);
        }
        Doc::group(true, Doc::concat(parts))
    }

    /// A bareword call whose continued arguments hang below its first one.
    ///
    /// The hanging offset is the width of the name plus a space, counted from
    /// the line's own indent — so it lands under the first argument only when
    /// the name is what the line starts with. A call written mid-line takes the
    /// ordinary continuation indent instead; measured from an indent the name is
    /// nowhere near, the offset put `bbb` two columns right of its own list.
    fn list_call(&mut self, node: &SyntaxNode) -> Doc {
        let name = ast::child::<SubName>(node).map(|name| name.syntax().clone());
        let arguments = ast::child::<ListExpr>(node).map(|list| list.syntax().clone());
        let list_level = self.takes_the_list_level(node);
        let hanging = name
            .as_ref()
            .zip(arguments.as_ref())
            .and_then(|(name, arguments)| {
                let is_identifier = name
                    .first_token()
                    .is_some_and(|token| token.token_kind() == TokenKind::IDENT);
                let name = SyntaxElement::Node(name.clone());
                let arguments = SyntaxElement::Node(arguments.clone());
                (is_identifier && !self.has_user_newline_between(&name, &arguments))
                    .then(|| name.to_string().width() + 1)
            });
        let placed_beside_the_name = placed_beside_the_name(node);
        // A first argument that ends at a brace of its own gives no column to
        // hang under either: `foo {\n 1;\n}` ends its line at the `}` rather
        // than beside the name, and an offset counted from the name put what
        // followed four columns right of the brace that closed it.
        let leading_broken_block = arguments
            .as_ref()
            .and_then(|arguments| arguments.children().next())
            .is_some_and(|first| self.owns_a_broken_block(&first));

        // `Some(None)` puts the lines the call swallowed at the level of the
        // list around them — its own hanging column where it has one, and the
        // statement's level where it has none; `None` leaves them to the
        // ordinary continuation indent.
        let offset = if placed_beside_the_name {
            None
        } else if list_level {
            Some(None)
        } else if leading_broken_block {
            None
        } else {
            hanging.map(Some)
        };

        self.sequence_with(node, |this, child| match offset {
            Some(offset) if child.node_kind() == NodeKind::LIST_EXPR => {
                Doc::hanging(offset, this.node(child))
            }
            _ => this.node(child),
        })
    }

    /// What goes between two adjacent children.
    ///
    /// One function, with the parent's kind available, and no writer call
    /// that goes around it.
    fn separator(
        &mut self,
        previous: &SyntaxElement,
        next: &SyntaxElement,
        parent: Option<NodeKind>,
    ) -> Vec<Doc> {
        let mut parts = Vec::new();

        // An anchor goes immediately before the thing it aligns.
        parts.extend(self.anchor(next, parent));

        let wants_space = self.wants_space(previous, next, parent);
        let deferred_terminator = !wants_space
            && next
                .as_token()
                .is_some_and(|token| token.token_kind() == T![";"])
            && self.has_user_newline_between(previous, next);
        // A comment written in a gap that takes no space still has to go on a
        // line, and the line it goes on is a continuation of the expression it
        // was written inside. `$bar->foo()\n# why\n->bar()` had no separator at
        // all, so the comment and the rest of the chain under it came back at
        // the statement's own level — the comment in column 0 of a statement
        // indented four.
        let deferred_comment = !wants_space && self.has_user_comment_between(previous, next);
        // `->` hugs on both sides, but a newline written against one is a line
        // the writer drew and not spacing: a chain broken across lines was
        // broken on purpose, and it is the one break in a long chain that
        // carries any meaning (docs/formatting.md NEWLINE-4). Dropped with the
        // rest of the gap, `$obj\n    ->one\n    ->two` came back as one line,
        // and a chain whose middle call held an argument list written across
        // lines came back with everything after that list's `)` glued onto the
        // closing brace's line. Either side of the arrow: `$obj->\n    method`
        // is the same break written one token later, and the writer who put it
        // there gets the same answer.
        let deferred_arrow = !wants_space
            && [previous, next]
                .iter()
                .filter_map(|element| element.as_token())
                .any(|token| token.token_kind() == T!["->"])
            && self.has_user_newline_between(previous, next);
        if !wants_space && !deferred_terminator && !deferred_comment && !deferred_arrow {
            return parts;
        }

        // A newline the user put here is kept, and the continuation is indented
        // by the enclosing Indent (the formatter contract) — no separate rule for
        // continuation indent, with no separate branch per syntax shape. A
        // deferred `;` and a broken chain are the tight-spacing exceptions:
        // `$obj->method\n# why\n;` still needs the break so its comment and
        // terminator remain a continuation, and `$obj\n    ->method` needs it so
        // the arrow stays on the line it was written on, even though neither
        // one-line spelling has a space.
        // A block's opening brace is placed by the formatter, not the user
        // (docs/formatting.md NEWLINE-2), so a newline before it is not preserved.
        // A chained keyword goes on the closing brace's line whatever the user
        // wrote (docs/formatting.md NEWLINE-3), so the newline before one is no more
        // preserved than the one before a brace. Keeping it produced `}` and
        // then an indented `else {` with its body at the same column.
        let placed_by_the_formatter = next.as_node().is_some_and(|node| {
            matches!(
                node.node_kind(),
                NodeKind::BLOCK
                    | NodeKind::ELSIF_CLAUSE
                    | NodeKind::ELSE_CLAUSE
                    | NodeKind::CATCH_CLAUSE
                    | NodeKind::FINALLY_CLAUSE
                    | NodeKind::CONTINUE_CLAUSE
            )
        });

        if !placed_by_the_formatter && self.has_user_newline_between(previous, next) {
            // A block written across lines ended that line itself, so the
            // newline after its `}` is not a wrap and takes no continuation
            // indent. `map {\n}\nsort {\n} @array` came back with `sort {`
            // indented and its contents and closing brace not.
            //
            // A bareword call swallows the rest of the list it was written
            // along (`list_separator_before`), and what it swallowed is still
            // the list's elements to whoever wrote them. The break after one of
            // them ends an element rather than wrapping a line, so it takes the
            // level the list is written at and not a continuation indent.
            let wraps = !self.ends_its_own_line(previous)
                && !self.ends_a_swallowed_element(previous, parent);
            parts.push(Doc::UserLine {
                broken: true,
                wraps,
            });
        } else if wants_space {
            parts.push(Doc::Space);
        }
        parts
    }

    /// Does this separator end an element a bareword call swallowed?
    ///
    /// `[\n    object {...},\n    object {...},\n]` is one call to camello:
    /// an unknown bareword is a list operator, so the second `object` is an
    /// argument of the first. The brackets break, so they put one element on
    /// each line, and the two the writer wrote are two of them — the break
    /// between them ends an element rather than wrapping a line, and takes the
    /// brackets' own level. [`Self::element_of_a_broken_list`] is that reading,
    /// asked of the call instead of the break after it.
    ///
    /// Brackets that stay flat keep the writer's lines as they are, and a wrap
    /// in them is a wrap: `('x', f Str,\n    bbb => 2)` indents. Neither is a
    /// call that swallowed nothing: `unless (\n    print $fh "a",\n    $b,\n)`
    /// is the arguments of one `print` wrapping, and they take the indent a
    /// wrap takes.
    fn ends_a_swallowed_element(&self, previous: &SyntaxElement, parent: Option<NodeKind>) -> bool {
        if parent != Some(NodeKind::LIST_EXPR) {
            return false;
        }
        let Some(separator) = previous
            .as_token()
            .filter(|token| matches!(token.token_kind(), T![","] | T!["=>"]))
        else {
            return false;
        };
        separator
            .parent()
            .and_then(|list| list.parent())
            .filter(|call| call.node_kind() == NodeKind::LIST_CALL_EXPR)
            .is_some_and(|call| {
                !placed_beside_the_name(&call) && self.element_of_a_broken_list(&call)
            })
    }

    /// Does this node hold a block that will be written across lines?
    ///
    /// Its own children only. A block deeper than that belongs to a construct
    /// of its own, which is rooted where *it* begins.
    fn owns_a_broken_block(&mut self, node: &SyntaxNode) -> bool {
        ast::children::<Block>(node).any(|block| self.block_breaks(block.syntax()))
    }

    /// Will this block be written across lines?
    fn block_breaks(&mut self, block: &SyntaxNode) -> bool {
        !self.block_can_be_flat(block)
    }

    /// Does this element finish on a line of its own, at the level the
    /// statement started at?
    ///
    /// A block that cannot be flat does: its closing brace is the last thing on
    /// its line and sits where the construct began.
    fn ends_its_own_line(&mut self, element: &SyntaxElement) -> bool {
        let Some(node) = element.as_node() else {
            return false;
        };
        node.node_kind() == NodeKind::BLOCK && self.block_breaks(node)
    }

    /// The anchor that goes immediately before this child, if it aligns.
    fn anchor(&self, next: &SyntaxElement, parent: Option<NodeKind>) -> Option<Doc> {
        self.anchor_class(next, parent)
            .map(|(class, tail)| Doc::Anchor(class, tail))
    }

    /// The class this child is an alignment point for, and how much of it has to
    /// end at the group's column.
    fn anchor_class(
        &self,
        next: &SyntaxElement,
        parent: Option<NodeKind>,
    ) -> Option<(AnchorClass, usize)> {
        // A `use` line is a table of two columns — the module, then what is
        // taken from it — so what the lines agree on is where the second
        // begins. The anchor is on the import list, which is a node and not a
        // token: there is no operator here to align on, only a gap.
        if self.options.align_use_imports
            && matches!(parent, Some(NodeKind::USE_STMT | NodeKind::NO_STMT))
            && next
                .as_node()
                .is_some_and(|node| node.node_kind() == NodeKind::LIST_EXPR)
        {
            return Some((AnchorClass::UseImports, 0));
        }
        let token = next.as_token()?;
        if token.token_kind().is_assignment_op() && parent == Some(NodeKind::ASSIGN_EXPR) {
            // The whole operator: `=`, `-=` and `||=` line up on their `=`
            // (docs/formatting.md ALIGNMENT-2).
            return Some((AnchorClass::Assign, token.text().width()));
        }
        if token.token_kind() == T!["=>"] {
            let class = AnchorClass::FatComma {
                depth: self.fat_comma_depth,
                hashes: self.fat_comma_hashes,
            };
            return Some((class, 0));
        }
        if matches!(token.token_kind(), T!["//"] | T!["||"])
            && parent == Some(NodeKind::BINARY_EXPR)
        {
            return Some((AnchorClass::Fallback, 0));
        }
        if parent == Some(NodeKind::STMT_MODIFIER) && token.token_kind().is_stmt_modifier() {
            return Some((AnchorClass::PostfixKeyword, 0));
        }
        None
    }

    fn wants_space(
        &self,
        previous: &SyntaxElement,
        next: &SyntaxElement,
        parent: Option<NodeKind>,
    ) -> bool {
        let before = previous.as_token().map(TokenExt::token_kind);
        let after = next.as_token().map(TokenExt::token_kind);

        // Nothing hugs a `;` or a `,` on its left.
        if matches!(after, Some(T![";"] | T![","])) {
            return false;
        }
        // `->` binds tight on both sides, and so does a postfix dereference,
        // which is an arrow with its target glued on.
        if before == Some(T!["->"]) || after == Some(T!["->"]) {
            return false;
        }
        if after.is_some_and(is_postfix_deref) {
            return false;
        }
        // `$invocant->&name(...)`: the `&` introduces the name and belongs to
        // it, the same way the arrow before it does.
        if before == Some(TokenKind::BITWISE_AND) && parent == Some(NodeKind::METHOD_CALL_EXPR) {
            return false;
        }
        // A sigil is part of the name that follows it — except a signature
        // placeholder, which is a bare `$` holding a slot. `$ = 1` must not
        // close up into `$= 1`, which reads as the `$=` variable.
        if before.is_some_and(TokenKind::is_sigil) {
            return parent == Some(NodeKind::SIGNATURE_PARAM);
        }

        // An argument list hugs the name it belongs to: `foo(1)`, not `foo (1)`.
        // The parenthesis is inside ARG_LIST, so the test is on the node.
        if next.as_node().is_some_and(|node| {
            matches!(node.node_kind(), NodeKind::ARG_LIST | NodeKind::ATTR_ARGS)
        }) {
            return false;
        }

        // Heredoc bodies, POD and `__DATA__` start where they start. Inserting
        // anything before one would change what it contains.
        if matches!(
            after,
            Some(
                TokenKind::HEREDOC_CONTENT
                    | TokenKind::HEREDOC_END
                    | TokenKind::POD_CONTENT
                    | TokenKind::DATA_CONTENT
            )
        ) || before.is_some_and(|kind| kind.is_heredoc_body() || kind == TokenKind::POD_CONTENT)
        {
            return false;
        }

        // Subscripts and call parentheses hug what they apply to.
        if matches!(after, Some(T!["["] | T!["("]))
            && matches!(
                parent,
                Some(
                    NodeKind::ARRAY_SUBSCRIPT_EXPR
                        | NodeKind::HASH_SUBSCRIPT_EXPR
                        | NodeKind::CODE_CALL_EXPR
                        | NodeKind::CALL_EXPR
                        | NodeKind::METHOD_CALL_EXPR
                        | NodeKind::SUB_SIGNATURE
                        | NodeKind::SUB_PROTOTYPE
                        | NodeKind::ATTR_ARGS
                )
            )
        {
            return false;
        }
        // A subscript hugs what it applies to — `$h{a}{b}` — and its brackets
        // hug a name and open up around anything else: `$h->{key}`, `$h->{$k}`,
        // but `$h->{ $o->meth }` and `@x{ 'a', 'b' }` (docs/formatting.md
        // SPACING-7). The same reading as a dereference's braces below, and as a
        // literal's: a bracket closes up around a name because the two read as
        // one word, and a subscript holding an expression is not one word.
        if matches!(
            parent,
            Some(
                NodeKind::HASH_SUBSCRIPT_EXPR
                    | NodeKind::ARRAY_SUBSCRIPT_EXPR
                    | NodeKind::POSTFIX_ARRAY_SLICE_EXPR
                    | NodeKind::POSTFIX_HASH_SLICE_EXPR
            )
        ) {
            if matches!(after, Some(T!["{"] | T!["["])) {
                return false;
            }
            if matches!(after, Some(T!["}"] | T!["]"])) || matches!(before, Some(T!["{"] | T!["["]))
            {
                let subscript = previous
                    .parent()
                    .or_else(|| next.parent())
                    .and_then(|node| ast::child::<Subscript>(&node));
                // No `SUBSCRIPT` node means empty brackets, which stay empty.
                return subscript.is_some_and(|subscript| self.pads_inside(subscript.syntax()));
            }
        }
        // A dereference's braces hug a name and open up around anything else:
        // `@{$x}`, but `@{ $ref->{bar} }` (SPACING-7). The sigil rule above has
        // already closed the gap between the sigil and the brace.
        if parent == Some(NodeKind::BLOCK_DEREF_EXPR)
            && (matches!(after, Some(T!["}"])) || matches!(before, Some(T!["{"])))
        {
            // No child node at all means the braces hold something that is not
            // an expression — `${^MATCH}`, whose name is the caret and the word
            // together. A space there names a different variable, which no
            // token-stream comparison can see.
            let deref = previous.parent().or_else(|| next.parent());
            return deref
                .and_then(|node| node.children().next())
                .is_some_and(|inner| !is_simple_term(&inner));
        }
        // Nothing between a prefix operator and its operand.
        if parent == Some(NodeKind::PREFIX_EXPR) || parent == Some(NodeKind::REFERENCE_EXPR) {
            if let Some(kind) = before {
                if matches!(
                    kind,
                    T!["!"] | T!["~"] | T!["\\"] | T!["-"] | T!["+"] | T!["++"] | T!["--"]
                ) {
                    return false;
                }
            }
        }
        // `$i++`.
        if parent == Some(NodeKind::POSTFIX_EXPR) && matches!(after, Some(T!["++"] | T!["--"])) {
            return false;
        }
        // Inside quote-like runs nothing is inserted at all; the delimiters and
        // the content are one lexical unit.
        if parent.is_some_and(is_quote_like_node) {
            return false;
        }
        // The same, keyed on the token rather than on the node that should be
        // holding it. A DELIMITER exists only as part of a quote-like run, so it
        // is tight wherever it is found — including inside an ERROR node, where
        // the run's own node is missing and the rule above cannot fire. Without
        // it a misparsed `s/xx\z//;` becomes `s/xx \ z /  /;`, and then grows by
        // two spaces on every further pass.
        if before == Some(TokenKind::DELIMITER) || after == Some(TokenKind::DELIMITER) {
            return false;
        }
        // `Foo::Bar` and `$#array`.
        if before == Some(T!["::"]) || after == Some(T!["::"]) {
            return false;
        }
        // `LOOP:` — a label's colon hugs its name (SPACING-11). Everywhere
        // else `:` is the ternary's and takes spaces.
        if parent == Some(NodeKind::LABEL) && after == Some(T![":"]) {
            return false;
        }
        if before == Some(TokenKind::FILE_TEST_OP) {
            return true;
        }
        // An empty delimiter pair stays empty.
        if matches!(before, Some(T!["("] | T!["["])) || matches!(after, Some(T![")"] | T!["]"])) {
            return false;
        }
        true
    }

    /// Whether the source has a comment between two adjacent children.
    ///
    /// The same gap `has_user_newline_between` reads, asked about the trivia
    /// that cannot be dropped: a comment is kept whatever the spacing rule
    /// between its neighbours is, so the line break carrying it is kept too.
    fn has_user_comment_between(&self, previous: &SyntaxElement, next: &SyntaxElement) -> bool {
        self.gap_contains(previous, next, TokenKind::COMMENT)
    }

    /// Whether the source has a line break between two adjacent children.
    fn has_user_newline_between(&self, previous: &SyntaxElement, next: &SyntaxElement) -> bool {
        self.gap_contains(previous, next, TokenKind::NEWLINE)
    }

    /// Whether the gap between two adjacent children holds trivia of this kind.
    ///
    /// The gap between them is exactly the previous token's trailing trivia plus
    /// the next token's leading trivia (the trivia model), and because no node's
    /// range includes trivia, that is the whole gap — no guessing from node
    /// extents, and nothing from *after* `next` can leak in.
    fn gap_contains(
        &self,
        previous: &SyntaxElement,
        next: &SyntaxElement,
        kind: TokenKind,
    ) -> bool {
        let is_kind = |item: &Trivia| item.kind == kind;

        let after_previous = last_token_of(previous)
            .map(|token| self.trivia.of(token.text_range()))
            .is_some_and(|trivia| trivia.trailing.iter().any(is_kind));
        if after_previous {
            return true;
        }

        first_token_of(next)
            .map(|token| self.trivia.of(token.text_range()))
            .is_some_and(|trivia| trivia.leading.iter().any(is_kind))
    }

    fn token(&mut self, token: &SyntaxToken) -> Doc {
        let kind = token.token_kind();
        let text = if kind.is_heredoc_body() {
            // A heredoc body owns whole lines and starts in column 0, wherever
            // the marker that opened it was written (the parser contract), and
            // so it is never a `Raw`, which starts at the current column: the
            // first line would be indented into the string and the terminator
            // out of being a terminator, and perl could not read the output back.
            let terminator = kind != TokenKind::HEREDOC_CONTENT;
            let lines = Doc::VerbatimLines(token.text().into());
            if terminator {
                // Nothing else belongs on the terminator's line.
                Doc::concat(vec![lines, Doc::HardLine])
            } else {
                lines
            }
        } else if kind.is_verbatim() {
            Doc::Raw(token.text().into())
        } else {
            Doc::Token(token.clone())
        };

        // A quote-like operator is scanned as one atomic run (the lexer contract), so
        // its parts are one lexical unit: a comment can precede the run or
        // follow it, and there is nowhere in between for one to be. Only the
        // outermost tokens ask, which leaves no interior token able to claim a
        // comment and emit it a second time inside the literal.
        let (asks_leading, asks_trailing) = run_edges(token);

        let leading = if asks_leading {
            self.leading_docs(token)
        } else {
            Doc::Nil
        };
        // A comment sitting between a header and its brace belongs after the
        // brace, because the brace does not move (docs/formatting.md NEWLINE-2).
        // `block` emits it there.
        let trailing = if !asks_trailing || self.brace_follows(token) {
            Doc::Nil
        } else {
            self.trailing_comment(token)
        };
        if leading.is_nil() && trailing.is_nil() {
            return text;
        }
        Doc::concat(vec![leading, text, trailing])
    }

    /// A `format` declaration: header laid out, picture lines untouched.
    ///
    /// The header is ordinary code and takes the statement's indentation. The
    /// picture lines are not: `@<<<<` is a field five characters wide, so every
    /// character of them, leading whitespace included, is reproduced where it
    /// was.
    fn format_decl(&mut self, node: &SyntaxNode) -> Doc {
        let mut parts = vec![self.leading_docs_of(node)];
        for token in node
            .children_with_tokens()
            .filter_map(|child| child.into_token())
        {
            match token.token_kind() {
                TokenKind::FORMAT_CONTENT => parts.push(Doc::VerbatimLines(token.text().into())),
                kind if kind.is_trivia() => {}
                // No `Doc::Space` between them: the header arrives as the
                // keyword and one raw span that already holds the writer's
                // spacing, so inserting more would double it.
                _ => parts.push(Doc::Token(token)),
            }
        }
        Doc::concat(parts)
    }

    fn qw(&mut self, node: &SyntaxNode) -> Doc {
        let (leading, trailing) = self.trivia_around(node);
        let mut it = tokens(node);
        let mut next = |kind| it.next().filter(|token| token.token_kind() == kind);
        let (Some(_), Some(opening), Some(qw_string), Some(closing)) = (
            next(TokenKind::QW_KW),
            next(TokenKind::DELIMITER),
            next(TokenKind::QW_STRING),
            next(TokenKind::DELIMITER),
        ) else {
            return self.quote_like(node);
        };

        let end = opening.text_range().end() - node.text_range().start();
        // "qw("
        let prefix = node.text().slice(..end).to_string();
        let qw_string_text = qw_string.text();
        let broken = match qw_string_text.split_once('\n') {
            // One line case
            None => {
                let words = qw_words(qw_string_text).collect::<Vec<_>>();
                let padded = !words.is_empty() && qw_string_text.starts_with(QW_WHITESPACE);
                return Doc::concat(vec![
                    leading,
                    Doc::Raw(prefix.into()),
                    if padded { Doc::Space } else { Doc::Nil },
                    Doc::Raw(words.join(" ").into()),
                    if padded { Doc::Space } else { Doc::Nil },
                    Doc::Token(closing),
                    trailing,
                ]);
            }
            Some((first, _)) => first.trim_ascii().is_empty(),
        };

        // The empty line after `qw(` of a broken `qw`, and the one before a
        // closer written on a line of its own, are where the brackets end
        // rather than lines of words, so they are left out. Every empty line
        // that remains is a blank line between words.
        let lines = qw_string_text
            .split('\n')
            .map(str::trim_ascii)
            .collect::<Vec<_>>();
        let own_line = lines.last().is_some_and(|line| line.is_empty());
        let words = &lines[usize::from(broken)..lines.len() - usize::from(own_line)];

        // The same shapes `delimited` builds a bracket from, so that a change
        // to how brackets close reaches `qw(...)` too.
        let mut items = Vec::new();
        for (i, line) in words.iter().enumerate() {
            if i > 0 || broken {
                items.push(if broken {
                    Doc::SoftLine
                } else {
                    // A user wrap, not a `HardLine`: the continuation level is
                    // taken at the first one, and a `HardLine` would leave the
                    // words at the column of `qw(`.
                    Doc::UserLine {
                        broken: true,
                        wraps: true,
                    }
                });
            }
            items.push(if line.is_empty() {
                Doc::BlankLine
            } else {
                Doc::Raw((*line).into())
            });
        }

        let body = if broken {
            Doc::group(
                true,
                Doc::concat(vec![
                    Doc::Raw(prefix.into()),
                    Doc::rooted(Doc::hanging(
                        Some(0),
                        Doc::concat(vec![
                            Doc::indent(Doc::concat(items)),
                            Doc::SoftLine,
                            Doc::Token(closing),
                        ]),
                    )),
                ]),
            )
        } else {
            // Rooted, so that a `qw(` written on a wrapped line (`? qw(a\nb\n)`)
            // places its words and its closer from that line (INDENT-4).
            Doc::concat(vec![
                Doc::Raw(prefix.into()),
                Doc::rooted(Doc::concat(vec![
                    Doc::continuation(Doc::concat(items)),
                    if own_line { Doc::HardLine } else { Doc::Nil },
                    Doc::Token(closing),
                ])),
            ])
        };
        Doc::concat(vec![leading, body, trailing])
    }

    /// A quote-like operator: one lexical run (the lexer contract), and so one atom.
    ///
    /// Emitted token by token, the closing delimiter of a run whose content
    /// spans lines is a token like any other: it starts a line, and a line that
    /// starts gets the enclosing indentation. `q{\nalpha\n}` would come out with
    /// its `}` indented — inside the string, where it changes the value. The
    /// run's own source text is the one rendering that cannot be wrong.
    fn quote_like(&mut self, node: &SyntaxNode) -> Doc {
        let (leading, trailing) = self.trivia_around(node);
        Doc::concat(vec![
            leading,
            Doc::Raw(node.text().to_string().into()),
            trailing,
        ])
    }

    /// POD, `__DATA__`, a `format` picture and heredoc bodies: the region's
    /// source text, reproduced where it was.
    ///
    /// One `VerbatimLines` for the whole node rather than one per token. These
    /// constructs exist in column 0 and nowhere else — the lexer recognises
    /// `=head1` and `__END__` at a line start and there only (the lexer contract) — so
    /// indenting one produces output that no longer contains it. Emitting them
    /// token by token would put the first in column 0 and leave the rest to pick
    /// up the enclosing block's indentation, which is the same mistake one token
    /// along.
    fn verbatim(&mut self, node: &SyntaxNode) -> Doc {
        let leading = self.leading_docs_of(node);
        Doc::concat(vec![
            leading,
            Doc::VerbatimLines(node.text().to_string().into()),
        ])
    }

    /// Does this bracketed construct break at its seed — a newline straight
    /// after the opening delimiter (docs/formatting.md INDENT-2), or a comment
    /// it has to break for?
    fn breaks_at_its_seed(&self, node: &SyntaxNode, opening: Option<&SyntaxToken>) -> bool {
        self.contains_comment(node)
            || (self.heredoc_markers_in(node) == 0
                && opening.is_some_and(|token| self.newline_follows(token)))
    }

    /// Is this node an element of a list whose brackets break?
    ///
    /// Such a list puts one element per line ([`Self::list_items`]), so an
    /// element written after a `,` begins a line whether or not the writer put
    /// it on one.
    fn element_of_a_broken_list(&self, node: &SyntaxNode) -> bool {
        let Some(list) = node
            .parent()
            .filter(|parent| parent.node_kind() == NodeKind::LIST_EXPR)
        else {
            return false;
        };
        let Some(parent) = list.parent() else {
            return false;
        };
        // A bareword call swallows the rest of the list it was written along
        // (`list_separator_before`), so what the tree calls its argument is an
        // element of whatever list the call itself is an element of: `[\n f 1,\n
        // g 2,\n]` is one call to camello and two elements to whoever wrote it.
        if parent.node_kind() == NodeKind::LIST_CALL_EXPR {
            return list_separator_before(node) && self.element_of_a_broken_list(&parent);
        }
        let Some(brackets) = Some(parent).filter(|parent| {
            matches!(
                parent.node_kind(),
                NodeKind::ARG_LIST
                    | NodeKind::PAREN_EXPR
                    | NodeKind::ANON_ARRAY
                    | NodeKind::ANON_HASH
            )
        }) else {
            return false;
        };
        // No node's range begins on trivia (the trivia model), so the first
        // token is the opening bracket.
        let opening = brackets.first_token();
        self.breaks_at_its_seed(&brackets, opening.as_ref())
    }

    /// Should the lines this call swallowed sit at the level of the list around
    /// it, rather than hang under its first argument?
    ///
    /// A list whose brackets break puts every element on a line at the
    /// brackets' level, so anything below one of them belongs there too — they
    /// are elements to whoever wrote them, whatever camello made of them. Where
    /// the brackets do not break, the output keeps the writer's own lines, and
    /// a call written after a separator on a line it shares is the same case
    /// one line at a time.
    ///
    /// The second half asks the input, and may: with the brackets flat there is
    /// no break for the formatter to add, so the answer is the same on the next
    /// pass (the formatter contract, I2). The first half does not ask at all.
    fn takes_the_list_level(&self, node: &SyntaxNode) -> bool {
        if self.element_of_a_broken_list(node) {
            return true;
        }
        list_separator_before(node)
            && !node
                .first_token()
                .is_none_or(|first| self.begins_its_line(&first))
    }

    /// A closing delimiter, split into what was written inside it and the
    /// delimiter itself.
    ///
    /// The two go in different places. An own-line comment takes the
    /// indentation of where it is (docs/formatting.md COMMENT-2), and where it
    /// is, is inside the brackets — it is the last line of the contents, not the
    /// first of whatever the delimiter closes onto. Left attached to the
    /// delimiter it came back at the enclosing level, so `#>>>` sat in column 0
    /// under a `#<<<` the contents had indented.
    fn closing_delimiter(&mut self, token: &SyntaxToken) -> (Doc, Doc) {
        let inside = self.leading_docs(token);
        let trailing = if self.brace_follows(token) {
            Doc::Nil
        } else {
            self.trailing_comment(token)
        };
        let delimiter = if trailing.is_nil() {
            Doc::Token(token.clone())
        } else {
            Doc::concat(vec![Doc::Token(token.clone()), trailing])
        };
        (inside, delimiter)
    }

    /// The own-line comments and blank lines written before this node.
    ///
    /// Nodes emitted as one verbatim region never reach [`Self::token`], so
    /// without this the comment above a `__DATA__` or a `=head1` is simply not
    /// emitted.
    /// What a node written as one piece carries with it: the trivia before its
    /// first token, and a comment after its last.
    fn trivia_around(&mut self, node: &SyntaxNode) -> (Doc, Doc) {
        let leading = self.leading_docs_of(node);
        let trailing = match last_token(node) {
            Some(token) => self.trailing_comment(&token),
            None => Doc::Nil,
        };
        (leading, trailing)
    }

    fn leading_docs_of(&mut self, node: &SyntaxNode) -> Doc {
        match first_token(node) {
            Some(token) => self.leading_docs(&token),
            None => Doc::Nil,
        }
    }

    /// The comment that sat before this block's brace, to be emitted after it.
    ///
    /// The same predicate that suppressed it decides whether it is here, so the
    /// two cannot disagree about who owns it: were they to, a bare block after
    /// another statement would have the previous statement's trailing comment
    /// claimed by `brace_follows` and re-emitted here on the brace's line.
    fn comment_before_brace(&mut self, node: &SyntaxNode) -> Doc {
        let Some(previous) = first_token(node).and_then(|first| prev_code_token(&first)) else {
            return Doc::Nil;
        };
        if !self.brace_follows(&previous) {
            return Doc::Nil;
        }
        self.trailing_comment(&previous)
    }

    /// A block. Control-structure blocks always break; a `map`/`sub`/`do` block
    /// may stay on one line.
    fn block(&mut self, node: &SyntaxNode) -> Doc {
        let flat = self.block_can_be_flat(node);

        let mut body = Vec::new();
        if flat {
            // A `;` ends the statement it belongs to, so what separates the
            // next one from it is the space: `sub f { a; b }`.
            for (index, statement) in node.children().enumerate() {
                if index > 0 {
                    body.push(Doc::Space);
                }
                body.push(self.node(&statement));
            }
        } else {
            self.statements_into(node, &mut body);
        }

        let header_comment = self.comment_before_brace(node);

        // Error recovery can leave a block without one or both braces; emit what
        // is there rather than assuming a shape the tree does not have.
        //
        // Both comments end up on the brace's line, and they keep the order they
        // were written in: the one from before the brace first, the brace's own
        // trailing comment after it. `DBI::DBD::SqlEngine` writes a sentence
        // across the two and had it come back in reverse.
        let open = match first_child_token(node, T!["{"]) {
            Some(token) => {
                let leading = self.leading_docs(&token);
                let trailing = self.trailing_comment(&token);
                Some(Doc::concat(vec![
                    leading,
                    Doc::Token(token),
                    header_comment,
                    trailing,
                ]))
            }
            None => Some(header_comment),
        };
        // A comment written before the closing brace is the block's last line,
        // not the brace's first: it goes inside, at the statements' level.
        let (written_inside, close) = match last_child_token(node, T!["}"]) {
            Some(token) => {
                let (inside, delimiter) = self.closing_delimiter(&token);
                (inside, Some(delimiter))
            }
            None => (Doc::Nil, None),
        };

        if flat {
            let mut parts = Vec::new();
            parts.extend(open);
            let empty = body.is_empty();
            parts.push(Doc::Space);
            if !empty {
                parts.push(Doc::concat(body));
                parts.push(Doc::Space);
            }
            parts.extend(close);
            return Doc::group(false, Doc::concat(parts));
        }

        let mut parts = Vec::new();
        parts.extend(open);
        parts.push(Doc::HardLine);
        body.push(written_inside);
        parts.push(Doc::indent(Doc::statements(Doc::concat(body))));
        parts.extend(close);
        Doc::group(true, Doc::concat(parts))
    }

    /// GUESS: a block written on one line was meant to stay on one line.
    /// Evidence: no trailing `;`, no comment, and no newline in the source
    /// (docs/formatting.md NEWLINE-2).
    /// Wrong: only the shape changes, never the meaning.
    ///
    /// One rule for whether a block can be flat, decided from the structure.
    ///
    /// Memoised, and asking only about the *nearest* nested blocks. Without
    /// either, recursing into every descendant block makes each level re-answer
    /// the question for every level below it, and twenty nested `sub {` — forty
    /// characters of input — take minutes.
    fn block_can_be_flat(&mut self, node: &SyntaxNode) -> bool {
        let key = node.text_range().start();
        if let Some(&answer) = self.flat_blocks.get(&key) {
            return answer;
        }
        let answer = self.compute_block_can_be_flat(node);
        self.flat_blocks.insert(key, answer);
        answer
    }

    fn compute_block_can_be_flat(&mut self, node: &SyntaxNode) -> bool {
        crate::work::tick(crate::work::Work::FlatBlock);
        // Error recovery can leave a block with no closing brace. There is no
        // `{ x }` to fit on a line, so there is nothing to be flat, and saying
        // otherwise makes the output re-read as a different shape on the next
        // pass.
        if last_child_token(node, T!["}"]).is_none() {
            return false;
        }
        // A control structure's block always breaks (docs/formatting.md NEWLINE-2),
        // and an empty one is still a block: `if (1) {} else { 1; }` kept `{ }`
        // on the `if` line while the `else` broke, so the two branches of one
        // statement read as two different shapes.
        // `sub`, `do`, `map` and `try` blocks are not control structures: they
        // may hold a single value and stay on one line (the formatter contract).
        if node
            .parent()
            .map(|parent| parent.node_kind())
            .is_some_and(|kind| {
                matches!(
                    kind,
                    NodeKind::IF_STMT
                        | NodeKind::LOOP_STMT
                        | NodeKind::ELSIF_CLAUSE
                        | NodeKind::ELSE_CLAUSE
                        | NodeKind::CONTINUE_CLAUSE
                        | NodeKind::GIVEN_STMT
                        | NodeKind::WHEN_CLAUSE
                        | NodeKind::DEFAULT_CLAUSE
                        | NodeKind::PHASE_BLOCK
                        | NodeKind::BLOCK_STMT
                )
            })
        {
            return false;
        }
        // An empty block elsewhere is `{ }`; there is nothing to put on a line
        // of its own.
        let Some(last) = node.children().last() else {
            return !self.contains_comment(node);
        };
        if !self.options.allow_single_line_blocks {
            return false;
        }
        // A statement that was written across lines stays across lines, and a
        // block whose last statement ends in `;` reads as a body rather than a
        // value (the formatter contract: no trailing semicolon, no comment, no
        // source newline). The statements before it keep their own `;` — they
        // are what separates them on the line the writer put them all on.
        if self.contains_newline(node) {
            return false;
        }
        if last
            .children_with_tokens()
            .filter_map(|child| child.into_token())
            .any(|token| token.token_kind() == T![";"])
        {
            return false;
        }
        if self.contains_comment(node) {
            return false;
        }

        // A flat group must contain no hard line break, so a block that holds a
        // block that has to break cannot itself be flat. Keeping this a property
        // of the structure is what keeps a flag from having to carry it, and from
        // leaking past the block it was set for.
        //
        // Only the nearest nested blocks: each of them asks the same question of
        // its own, so the answer covers every depth without this level walking
        // there itself.
        for child in nearest_blocks(node) {
            if !self.block_can_be_flat(&child) {
                return false;
            }
        }
        true
    }

    /// A bracketed group: parentheses, an anonymous array or an anonymous hash.
    ///
    /// GUESS: a newline straight after the opening bracket means the group was
    /// meant to stand open (docs/formatting.md INDENT-2).
    /// Evidence: that newline, and nothing else. The rule is stable under
    /// re-formatting because a broken group's own output has the newline there
    /// (the formatter contract, I2).
    /// Wrong: only the shape changes, never the meaning.
    ///
    /// A group holding a comment is broken too, and that half is no guess: a
    /// comment runs to end of line, so it *is* a hard line break, and a flat
    /// group is by definition one that contains none. Leaving it out is how
    /// `my %h = ( # c\n a => 1,\n);` formatted to `my %h = ( # ca => 1,);`,
    /// with the entry commented out of existence.
    fn delimited(&mut self, node: &SyntaxNode, open: TokenKind, close: TokenKind) -> Doc {
        let opening = first_child_token(node, open);
        let closing = last_child_token(node, close);

        // A group that opened a heredoc owes the body to the line its marker is
        // on, and that body is emitted after the whole statement — so a group
        // that breaks puts it after the closing bracket instead, which is a
        // different program. Specio writes `sprintf(\n    <<'EOF', $x, $y );`
        // and got its format string back as two arguments and a stray block.
        // A comment still wins: a flat group would comment out the code after
        // it, and that is the greater loss.
        let broken = self.breaks_at_its_seed(node, opening.as_ref());

        // Every bracket, not only a hash: `override => [ x => sub {` puts the
        // `=>` of the array on the line of the one it is the value of, and a line
        // with two anchors of one class keeps neither of them.
        let is_hash = open == T!["{"];
        self.fat_comma_depth = self.fat_comma_depth.saturating_add(1);
        if is_hash {
            self.fat_comma_hashes = self.fat_comma_hashes.saturating_add(1);
        }

        // `children_with_tokens`, not `children`: a heredoc body is a token, and
        // it can be a direct child of the bracket its marker was written inside
        // — `f(\n    <<'A'\nbody\nA\n);` puts one right there. Walking only the
        // child nodes dropped it from the output, string and terminator both.
        let mut inner = Vec::new();
        for child in node.children_with_tokens() {
            match child {
                SyntaxElement::Node(child) => {
                    // `print( {$fh} @data )` and `map({ $_ } @list)`: the
                    // handle and the block are children of their own, beside the
                    // list, and nothing separates the two but the space perl
                    // needs to tell them apart. A `,` written after the block is
                    // part of the list and brings its own spacing.
                    if matches!(
                        child.node_kind(),
                        NodeKind::FILEHANDLE | NodeKind::SORT_COMPARATOR | NodeKind::BLOCK
                    ) && !comma_follows(&child)
                    {
                        inner.push(self.list_items(&child, broken));
                        inner.push(Doc::Space);
                        continue;
                    }
                    inner.push(self.list_items(&child, broken));
                }
                SyntaxElement::Token(token) if token.token_kind().is_heredoc_body() => {
                    inner.push(self.token(&token));
                }
                SyntaxElement::Token(_) => {}
            }
        }

        self.fat_comma_depth = self.fat_comma_depth.saturating_sub(1);
        if is_hash {
            self.fat_comma_hashes = self.fat_comma_hashes.saturating_sub(1);
        }

        let mut parts = Vec::new();
        if let Some(token) = &opening {
            parts.push(self.token(token));
        }

        // What was written between the last element and the closing bracket
        // belongs with the elements, at their level.
        let (written_inside, closing_doc) = match &closing {
            Some(token) => {
                let (inside, delimiter) = self.closing_delimiter(token);
                (inside, Some(delimiter))
            }
            None => (Doc::Nil, None),
        };

        let body = Doc::concat(inner);
        if body.is_nil() {
            // Empty but for a comment: the brackets break so that the comment
            // has a line of its own to be indented on. Empty but for a blank
            // line is not that — there is nothing on either side for it to
            // separate, and the brackets close up (BLANK_LINE-3).
            if self.contains_comment(node) {
                parts.push(Doc::indent(Doc::concat(vec![
                    Doc::HardLine,
                    written_inside,
                ])));
                parts.extend(closing_doc);
                return Doc::group(true, Doc::concat(parts));
            }
            parts.push(written_inside);
            parts.extend(closing_doc);
            return Doc::group(false, Doc::concat(parts));
        }

        if broken {
            // The contents are placed from the bracket, and the bracket from
            // the line it was opened on (INDENT-4): one level in from there,
            // and the closing bracket back at it. Measured from the statement's
            // own level instead, a bracket opened on a line that hangs put its
            // contents to the left of itself and closed them in column zero.
            //
            // The column the call around it hangs its arguments from is not one
            // the contents know anything about, either: they hang from nowhere
            // but this bracket.
            //
            // And a broken group puts one element on each line, so each of them
            // begins a continuation scope of its own the way a block's
            // statements do — a wrap in one takes its level for that element
            // and hands it back at the `,`, rather than carrying it to the
            // closing bracket.
            let mut inside = vec![
                Doc::indent(Doc::statements(Doc::concat(vec![
                    Doc::SoftLine,
                    body,
                    written_inside,
                ]))),
                Doc::SoftLine,
            ];
            inside.extend(closing_doc);
            // The bracket closes at the level of the line it was opened on
            // (INDENT-4) — but where the list it is an element of goes on after
            // it, that level is one to the left of the elements around it, and
            // the `}` closing an argument reads as closing the call. Rooted as
            // an element, it closes where its siblings are written. With
            // nothing written below it there is nothing for it to disagree
            // with, and it stays where INDENT-4 puts it.
            let root = if self.an_element_below_follows(node) {
                Doc::rooted_element
            } else {
                Doc::rooted
            };
            parts.push(root(Doc::hanging(Some(0), Doc::concat(inside))));
            return Doc::group(true, Doc::concat(parts));
        }

        // Parentheses are always tight, whatever the setting (SPACING-7).
        let spacious = open != T!["("] && self.pads_inside(node);
        if spacious {
            parts.push(Doc::Space);
        }
        // The contents are the continuation scope, and the closing bracket
        // is outside it: a bracket the user put on a line of its own belongs
        // at the column the construct started from, not at the level of the
        // arguments it closes. Without the break, `] ) )` collapsed onto one
        // line and nothing in the output showed which closed what.
        let own_line = closing
            .as_ref()
            .is_some_and(|token| self.closes_on_its_own_line(token, &body));
        parts.push(Doc::continuation(body));
        if own_line {
            parts.push(Doc::HardLine);
        } else if spacious {
            parts.push(Doc::Space);
        }
        parts.extend(closing_doc);
        // Flat, because the writer put something after the opening bracket and
        // so seeded no break — but written across lines all the same, and its
        // anchors have the several lines that alignment is a relation between.
        // `f($o,` and the `key => value` lines under it are a table, and were
        // the one table camello would not lay out.
        if self.contains_newline(node) {
            return Doc::group_across_lines(Doc::concat(parts));
        }
        Doc::group(false, Doc::concat(parts))
    }

    /// Does a flat bracket pair holding these contents pad its inside?
    ///
    /// docs/formatting.md SPACING-7: it depends on the configured spacing and
    /// how many items the brackets hold. An `a => 1` pair is two items, so
    /// `{ a => 1 }` keeps its spaces under Standard while `[$x]` stays tight.
    /// A literal and a subscript read the same way.
    fn pads_inside(&self, node: &SyntaxNode) -> bool {
        match self.options.delimiter_spacing {
            DelimiterSpacing::Tight => false,
            // A lone item closes the brackets up only where it is a name:
            // `[$x]` and `{ $single }` are what the arity rule was for, and
            // `[ map { $_->foo } @$list ]`, `{ $obj->qux }` and `[ foo($body) ]`
            // are what it caught by accident — a literal with something inside
            // it, squeezed against its own brackets because it held one thing.
            DelimiterSpacing::Standard => {
                Self::item_count(node) >= 2
                    || sole_item(node).is_some_and(|item| !is_simple_term(&item))
            }
            DelimiterSpacing::Loose => true,
        }
    }

    /// How many items a delimited literal holds, where both `,` and `=>`
    /// separate items (SPACING-7 counts `key => 'val'` as two).
    fn item_count(node: &SyntaxNode) -> usize {
        node.children()
            .map(|child| {
                if child.node_kind() == NodeKind::LIST_EXPR {
                    child.children().count()
                } else {
                    1
                }
            })
            .sum()
    }

    /// The elements of a list, one per line when the group is broken.
    fn list_items(&mut self, list: &SyntaxNode, broken: bool) -> Doc {
        if list.node_kind() != NodeKind::LIST_EXPR {
            return self.node(list);
        }

        let mut parts = Vec::new();
        for child in list.children_with_tokens() {
            match child {
                SyntaxElement::Node(node) => {
                    // A list element is not a statement, so it declares a shape
                    // only where it happens to be one. Declaring `None` here
                    // instead would end the enclosing statement's declaration
                    // partway through its own list.
                    if let Some(shape) = shape_key(&node) {
                        parts.push(Doc::Shape(Some(shape)));
                    }
                    parts.push(self.node(&node));
                }
                SyntaxElement::Token(token) if token.token_kind().is_trivia() => {}
                // A heredoc body sits between two elements of the list its
                // marker was written in. It places itself — whole lines, from
                // column 0 — so none of the separator rules below apply to it,
                // and the `Doc::Space` they would add would be written at the
                // start of the line after the terminator.
                SyntaxElement::Token(token) if token.token_kind().is_heredoc_body() => {
                    parts.push(self.token(&token));
                }
                SyntaxElement::Token(token) => {
                    // `=>` joins a key to its value; only `,` ends an element.
                    let ends_element = token.token_kind() == T![","];
                    // Two separators in a row are an empty element: `f(1,, 2)`,
                    // `f(k =>, 1)`, `f('a', => 1)`. The element between them is
                    // what the space would have gone around, so each separator
                    // spaces itself as it always does and neither adds a space
                    // for an element that is not there: a `,` hugs what is on
                    // its left, so nothing precedes it, and a `=>` whose left
                    // neighbour is a separator has its space already and no
                    // column of its own to align to.
                    let element = SyntaxElement::Token(token.clone());
                    let empty_before =
                        adjacent_separator(&element, rowan::Direction::Prev).is_some();
                    let empty_after =
                        adjacent_separator(&element, rowan::Direction::Next) == Some(T![","]);
                    if token.token_kind() == T!["=>"] && !empty_before {
                        parts.extend(self.anchor(&element, Some(NodeKind::LIST_EXPR)));
                        parts.push(Doc::Space);
                    }
                    let value_on_next_line =
                        token.token_kind() == T!["=>"] && self.newline_follows(&token);
                    let last = code_sibling(&element, rowan::Direction::Next).is_none();
                    let user_break = self.newline_follows(&token);
                    parts.push(self.token(&token));
                    if empty_after {
                        // Nothing at all: the next separator follows straight on.
                    } else if value_on_next_line {
                        parts.push(Doc::UserLine {
                            broken: true,
                            wraps: true,
                        });
                    } else if ends_element && !last {
                        // A broken group puts one element per line; a flat one
                        // still keeps a line break the user put here
                        // (docs/formatting.md POLICY-4).
                        parts.push(if broken {
                            Doc::Line
                        } else if user_break {
                            Doc::UserLine {
                                broken: true,
                                wraps: true,
                            }
                        } else {
                            Doc::Space
                        });
                    } else if !ends_element {
                        parts.push(Doc::Space);
                    }
                }
            }
        }
        Doc::concat(parts)
    }

    /// Does an element of the same list begin a line of its own after this one?
    ///
    /// Only such an element is written at the continuation level, and so only it
    /// can disagree with a closing delimiter that is not. `f({\n k => 1,\n}, 1, 0)`
    /// has siblings, and they are on the `}`'s own line with nothing to disagree
    /// about; `f({\n k => 1,\n},\n $x)` has one a line below, four columns to the
    /// right of the `}` that closes the argument beside it.
    ///
    /// This asks the input, and may: the list around it is flat — a bracket the
    /// writer opened mid-line is what put us here — so camello adds no break
    /// between its elements, and the writer's own newline is kept
    /// (docs/formatting.md POLICY-4). The answer is the same on the next pass (the
    /// formatter contract, I2).
    fn an_element_below_follows(&self, node: &SyntaxNode) -> bool {
        node.parent()
            .filter(|parent| parent.node_kind() == NodeKind::LIST_EXPR)
            .into_iter()
            .flat_map(|list| list.children())
            .any(|sibling| {
                sibling.text_range().start() >= node.text_range().end()
                    && sibling
                        .first_token()
                        .is_none_or(|first| self.begins_its_line(&first))
            })
    }

    /// Does the rest of this token's line hold no more code?
    ///
    /// A comment counts as reaching the newline, because it runs to one: there
    /// is no way to put anything after `# c` on its line and have it still be
    /// code. Reading a COMMENT as "not a newline" is what let the formatter
    /// believe a group with a comment in it could stay flat.
    ///
    /// Read off the token's trailing trivia, which runs to the end of its line
    /// and no further (the trivia model).
    fn newline_follows(&self, token: &SyntaxToken) -> bool {
        self.trivia
            .of(token.text_range())
            .trailing
            .iter()
            .any(|item| matches!(item.kind, TokenKind::NEWLINE | TokenKind::COMMENT))
    }

    /// Is this token the first code on its line?
    ///
    /// The gap the trivia model gives it and the code before it, asked for a
    /// newline; the first code in the file begins its line.
    fn begins_its_line(&self, token: &SyntaxToken) -> bool {
        prev_code_token(token).is_none_or(|previous| {
            self.has_user_newline_between(
                &SyntaxElement::Token(previous),
                &SyntaxElement::Token(token.clone()),
            )
        })
    }

    /// Does this closing bracket deserve the line of its own it was written on?
    ///
    /// Only where the contents in front of it wrapped too. A bracket closing
    /// something that fitted on one line is put back on that line — `func({}\n)`
    /// is one line's worth of code and comes out as one — but where the
    /// arguments broke across lines, the closer that ends them shows which
    /// bracket closes what, and the alternative is `] ) )` run together at the
    /// end of the last argument.
    ///
    /// Walks tokens rather than siblings: a closing bracket's left neighbour is
    /// inside the node before it.
    fn closes_on_its_own_line(&self, closing: &SyntaxToken, body: &Doc) -> bool {
        let written_on_its_own_line =
            prev_code_token(closing).is_some() && self.begins_its_line(closing);
        // …and only where the contents are going to occupy more than one line.
        // Asked of the document rather than of the source, because that is what
        // decides it: `Mail::Mailer` writes its list with the newline in front
        // of each comma, which is not a break the formatter keeps, so the
        // contents come out on one line — and a closer left on the next line
        // would be pulled back up by the pass after that (the formatter contract, I2).
        written_on_its_own_line && breaks(body)
    }
}

/// The node's children, less the trivia between them.
fn code_children(node: &SyntaxNode) -> impl Iterator<Item = SyntaxElement> {
    node.children_with_tokens().filter(|child| {
        !child
            .as_token()
            .is_some_and(|token| token.token_kind().is_trivia())
    })
}

/// The one thing this bracket holds, if it holds exactly one.
fn sole_item(node: &SyntaxNode) -> Option<SyntaxNode> {
    let only = |node: &SyntaxNode| {
        let mut children = node.children();
        let first = children.next()?;
        children.next().is_none().then_some(first)
    };
    let child = only(node)?;
    if child.node_kind() == NodeKind::LIST_EXPR {
        only(&child)
    } else {
        Some(child)
    }
}

/// A term a bracket closes up around: a variable or a literal, and nothing with
/// its own structure (docs/formatting.md SPACING-7).
fn is_simple_term(node: &SyntaxNode) -> bool {
    match node.node_kind() {
        NodeKind::SCALAR_VAR
        | NodeKind::ARRAY_VAR
        | NodeKind::HASH_VAR
        | NodeKind::CODE_VAR
        | NodeKind::TYPEGLOB_VAR
        | NodeKind::LITERAL
        // `${^MATCH}` is one name spelled with a caret in it, and `@{name}` a
        // symbolic reference to another: a space inside those braces names a
        // different variable, which no token-stream comparison can see.
        | NodeKind::SUB_NAME => true,
        // `-1` is a number with a sign on it and `\$x` a variable with a
        // backslash: what the brackets close up around is the operand. `$$sv`
        // and `@$pair` are the same shape, a variable with a sigil in front of
        // it.
        NodeKind::PREFIX_EXPR | NodeKind::REFERENCE_EXPR | NodeKind::DEREF_EXPR => node
            .children()
            .next()
            .is_some_and(|inner| is_simple_term(&inner)),
        // A bareword standing alone is a name — `$time->[c_sec]`, `$h->{-key}`.
        // With arguments beside it, it is a call, and a call has structure of
        // its own. A `qw(a b)` is not one of these: it is one lexical run
        // (the lexer contract) but it spells a list, and a list opens up.
        NodeKind::LIST_CALL_EXPR => {
            let mut children = node.children();
            let name = children.next();
            children.next().is_none()
                && name.is_some_and(|child| child.node_kind() == NodeKind::SUB_NAME)
        }
        _ => false,
    }
}

/// Will this document put anything on a line of its own?
///
/// A `Line` or `SoftLine` answers for the group that holds it, which is why the
/// question is asked of the group and not of them.
fn breaks(doc: &Doc) -> bool {
    match doc {
        Doc::HardLine | Doc::BlankLine | Doc::VerbatimLines(_) | Doc::Comment(_, _) => true,
        Doc::UserLine { broken, .. } => *broken,
        Doc::Raw(text) => text.contains('\n'),
        Doc::Group { broken, .. } => *broken || doc.children().iter().any(breaks),
        Doc::Concat(_)
        | Doc::Indent(_)
        | Doc::Continuation(_)
        | Doc::Rooted { .. }
        | Doc::Hanging { .. }
        | Doc::Statements(_) => doc.children().iter().any(breaks),
        Doc::Anchor(_, _)
        | Doc::Shape(_)
        | Doc::Space
        | Doc::Token(_)
        | Doc::Nil
        | Doc::Line
        | Doc::SoftLine => false,
    }
}

/// Does any of these ascending offsets fall inside the node?
fn contains(offsets: &[TextSize], node: &SyntaxNode) -> bool {
    let range = node.text_range();
    let index = offsets.partition_point(|&start| start < range.start());
    offsets.get(index).is_some_and(|&start| start < range.end())
}

/// Whatever the parser could not read, exactly as it was written.
///
/// Every layout rule the formatter has is a rule about a construct it
/// recognised. Inside an ERROR node it recognised nothing, so applying them
/// is applying rules for a shape that is not there: a quote-like run whose
/// node is missing gets spaced out at the delimiters, and the spaces are
/// inside the literal on the next pass. Copying the source is the one
/// behaviour that cannot make a file worse than it was.
fn error(node: &SyntaxNode) -> Doc {
    let parts = node
        .descendants_with_tokens()
        .filter_map(|child| child.into_token())
        .map(|token| Doc::Raw(token.text().into()))
        .collect();
    Doc::concat(parts)
}

/// The blocks inside this node that no other block lies between.
///
/// Answering a question about "every nested block" by asking it of these, and
/// letting each of them do the same, is what keeps the recursion linear: the
/// alternative visits a block once for every ancestor it has.
fn nearest_blocks(node: &SyntaxNode) -> Vec<SyntaxNode> {
    let mut found = Vec::new();
    let mut pending: Vec<SyntaxNode> = node.children().collect();
    while let Some(child) = pending.pop() {
        if child.node_kind() == NodeKind::BLOCK {
            found.push(child);
        } else {
            pending.extend(child.children());
        }
    }
    found
}

/// A run of own-line trivia: each comment on a line of its own, and each
/// newline a blank line.
fn trivia_docs(items: &[Trivia]) -> Doc {
    let mut parts = Vec::new();
    let mut items = items.iter().peekable();
    while let Some(item) = items.next() {
        match item.kind {
            TokenKind::COMMENT => {
                parts.push(Doc::Comment(item.text.clone(), Placement::OwnLine));
                parts.push(Doc::HardLine);
                // The newline that ends the comment's own line is not a blank
                // line.
                if items
                    .peek()
                    .is_some_and(|next| next.kind == TokenKind::NEWLINE)
                {
                    items.next();
                }
            }
            TokenKind::NEWLINE => parts.push(Doc::BlankLine),
            _ => {}
        }
    }
    Doc::concat(parts)
}

/// Is the nearest thing written before this token a heredoc body?
fn follows_heredoc_body(token: &SyntaxToken) -> bool {
    prev_code_token(token).is_some_and(|previous| previous.token_kind().is_heredoc_body())
}

/// The nearest token before this one that is not trivia, wherever it is.
fn prev_code_token(token: &SyntaxToken) -> Option<SyntaxToken> {
    tokens_before(token).find(|previous| !previous.token_kind().is_trivia())
}

/// The tokens before this one, nearest first, across node boundaries.
fn tokens_before(token: &SyntaxToken) -> impl Iterator<Item = SyntaxToken> {
    std::iter::successors(token.prev_token(), SyntaxToken::prev_token)
}

/// The nearest sibling in `direction` that is not trivia.
fn code_sibling(element: &SyntaxElement, direction: rowan::Direction) -> Option<SyntaxElement> {
    let step: fn(&SyntaxElement) -> Option<SyntaxElement> = match direction {
        rowan::Direction::Next => SyntaxElement::next_sibling_or_token,
        rowan::Direction::Prev => SyntaxElement::prev_sibling_or_token,
    };
    std::iter::successors(step(element), step).find(|sibling| {
        !sibling
            .as_token()
            .is_some_and(|token| token.token_kind().is_trivia())
    })
}

/// Whether this token may carry leading and trailing trivia of its own.
///
/// Both, unless it is inside an atomic quote-like run, where only the first
/// token of the run can be preceded by a comment and only the last can be
/// followed by one.
fn run_edges(token: &SyntaxToken) -> (bool, bool) {
    let Some(parent) = token.parent() else {
        return (true, true);
    };
    if !is_quote_like_node(parent.node_kind()) {
        return (true, true);
    }
    let mut children = parent
        .children_with_tokens()
        .filter_map(|child| child.into_token());
    let first = children.next();
    let last = parent
        .children_with_tokens()
        .filter_map(|child| child.into_token())
        .last();
    (first.as_ref() == Some(token), last.as_ref() == Some(token))
}

/// Statements that get a blank line on each side (docs/formatting.md BLANK_LINE-1).
fn wants_surrounding_blank_lines(node: &SyntaxNode) -> bool {
    matches!(node.node_kind(), NodeKind::SUB_DEF | NodeKind::PHASE_BLOCK)
}

/// Statements that get a blank line before them only.
fn wants_preceding_blank_line(node: &SyntaxNode) -> bool {
    matches!(node.node_kind(), NodeKind::POD | NodeKind::DATA_SECTION)
}

/// The list separator written directly against this one, if there is one.
///
/// Two separators with nothing between them are an empty element, which perl
/// allows and drops.
fn adjacent_separator(element: &SyntaxElement, direction: rowan::Direction) -> Option<TokenKind> {
    code_sibling(element, direction)
        .and_then(SyntaxElement::into_token)
        .map(|sibling| sibling.token_kind())
        .filter(|kind| matches!(kind, T![","] | T!["=>"]))
}

fn is_postfix_deref(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::POSTFIX_DEREF_ARRAY
            | TokenKind::POSTFIX_DEREF_HASH
            | TokenKind::POSTFIX_DEREF_SCALAR
            | TokenKind::POSTFIX_DEREF_ARRAY_LAST_INDEX
            | TokenKind::POSTFIX_DEREF_CODE
            | TokenKind::POSTFIX_DEREF_GLOB
    )
}

fn is_quote_like_node(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Q_EXPR
            | NodeKind::QQ_EXPR
            | NodeKind::QX_EXPR
            | NodeKind::QW_EXPR
            | NodeKind::M_EXPR
            | NodeKind::QR_EXPR
            | NodeKind::S_EXPR
            | NodeKind::TR_EXPR
    )
}

fn shape_key(node: &SyntaxNode) -> Option<ShapeKey> {
    let kind = node.node_kind();
    // A `use` and a `no` have nothing to walk for: what they declare is that
    // the statement above was one too, which is what keeps a block of them one
    // alignment group and ends it where the block does. One shape for both,
    // because `use` and `no` are written in one block and read as one table —
    // the keywords are the same width, so the columns were already agreeing on
    // paper before anything lined them up.
    if matches!(kind, NodeKind::USE_STMT | NodeKind::NO_STMT) {
        return Some(ShapeKey {
            statement: NodeKind::USE_STMT,
            declares: false,
            list_assignment: false,
        });
    }
    if !matches!(kind, NodeKind::EXPR_STMT | NodeKind::VAR_DECL_STMT) {
        return None;
    }
    // One walk, not two: this is asked of every statement in the file, and the
    // two questions it answers are both about nodes it passes on the way.
    let mut declares = false;
    let mut list_assignment = false;
    for child in node.descendants() {
        match child.node_kind() {
            NodeKind::VAR_DECL => declares = true,
            NodeKind::DECL_TARGET => {
                list_assignment = list_assignment
                    || child
                        .first_token()
                        .is_some_and(|token| token.token_kind() == T!["("]);
            }
            _ => {}
        }
        if declares && list_assignment {
            break;
        }
    }

    Some(ShapeKey {
        statement: kind,
        declares,
        list_assignment,
    })
}

fn first_token_of(element: &SyntaxElement) -> Option<SyntaxToken> {
    match element {
        SyntaxElement::Token(token) => Some(token.clone()),
        SyntaxElement::Node(node) => first_token(node),
    }
}

fn last_token_of(element: &SyntaxElement) -> Option<SyntaxToken> {
    match element {
        SyntaxElement::Token(token) => Some(token.clone()),
        SyntaxElement::Node(node) => last_token(node),
    }
}

/// The node's first token that is not trivia.
///
/// Walked from the node's own edge rather than by iterating its descendants: the
/// spacing rules ask this of both sides of every adjacent pair, and a subtree
/// walk makes that quadratic in the size of the statement.
fn first_token(node: &SyntaxNode) -> Option<SyntaxToken> {
    edge_token(node, node.first_token()?, rowan::Direction::Next)
}

/// The node's last token that is not trivia.
fn last_token(node: &SyntaxNode) -> Option<SyntaxToken> {
    edge_token(node, node.last_token()?, rowan::Direction::Prev)
}

/// From `token`, the first non-trivia token in `direction` that is still inside
/// `node`. Stepping past the node's own range is how a node of nothing but
/// trivia would otherwise answer with its neighbour's token.
fn edge_token(
    node: &SyntaxNode,
    token: SyntaxToken,
    direction: rowan::Direction,
) -> Option<SyntaxToken> {
    let range = node.text_range();
    let step: fn(&SyntaxToken) -> Option<SyntaxToken> = match direction {
        rowan::Direction::Next => SyntaxToken::next_token,
        rowan::Direction::Prev => SyntaxToken::prev_token,
    };
    std::iter::successors(Some(token), step)
        .take_while(|token| range.contains_range(token.text_range()))
        .find(|token| !token.token_kind().is_trivia())
}

/// The child tokens of `node` that are a `kind`.
fn child_tokens(node: &SyntaxNode, kind: TokenKind) -> impl Iterator<Item = SyntaxToken> {
    node.children_with_tokens()
        .filter_map(|child| child.into_token())
        .filter(move |token| token.token_kind() == kind)
}

fn first_child_token(node: &SyntaxNode, kind: TokenKind) -> Option<SyntaxToken> {
    child_tokens(node, kind).next()
}

fn last_child_token(node: &SyntaxNode, kind: TokenKind) -> Option<SyntaxToken> {
    child_tokens(node, kind).last()
}

/// Was this node written after a list separator — is it an element of a list
/// at all?
///
/// GUESS: the lines under a bareword call written along a list are the list's,
/// not the call's arguments.
/// Evidence: none — `a => f Str,` and the `bbb => 1` written under it are one
/// argument list to camello, because an unknown bareword is a list operator
/// (`grammar/builtins.rs`), and perl's own answer is in a prototype camello
/// cannot see.
/// Wrong: only the indent of those lines, never the meaning — they keep the
/// list's level instead of hanging under an argument list perl may not agree
/// the call has.
fn list_separator_before(node: &SyntaxNode) -> bool {
    adjacent_separator(&SyntaxElement::Node(node.clone()), rowan::Direction::Prev).is_some()
}

/// Is a filehandle or a block written beside this call's name?
///
/// Both are placed there rather than in the argument list, so the list has no
/// first argument for anything to hang under — and no level of its own either:
/// `print $fh "a",\n "b"` is one call whose arguments wrap, wherever it is
/// written, and the lines under `sort { ... }` are the sort's own.
fn placed_beside_the_name(node: &SyntaxNode) -> bool {
    node.children().any(|child| {
        matches!(
            child.node_kind(),
            NodeKind::FILEHANDLE | NodeKind::SORT_COMPARATOR | NodeKind::BLOCK
        )
    })
}

/// Is the next thing written after this node a `,`?
///
/// Asked of the block in `map({ $_ }, @list)`, where the comma is the first
/// token of the list beside it rather than a sibling of its own.
fn comma_follows(node: &SyntaxNode) -> bool {
    node.next_sibling_or_token().is_some_and(|next| match next {
        SyntaxElement::Token(token) => token.token_kind() == T![","],
        SyntaxElement::Node(node) => {
            first_token(&node).is_some_and(|token| token.token_kind() == T![","])
        }
    })
}
