//! The checks a walk reports from: a `return` against `Returns:`, a call's
//! arguments against the callee's parameters, a constructor's keys against
//! the class's attributes, and one value against one slot.

use super::*;

impl Pass<'_> {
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
    pub(super) fn check_return(&mut self, typed: &Typed, at: TextRange) {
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
    pub(super) fn check_returned_shape(&mut self, typed: &Typed, at: TextRange) {
        let declared = self.returns.list.clone();
        let found = Self::returned_shape(typed);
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
    pub(super) fn check_returned_alternation(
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
    pub(super) fn report_returned_width(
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
    pub(super) fn check_returned_slot(&mut self, value: &Type, slot: &Type, node: &SyntaxNode) {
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
    pub(super) fn returned_shape(typed: &Typed) -> ListShape {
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
    pub(super) fn check_constructor(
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
    pub(super) fn check_named<'pairs>(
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
    pub(super) fn report_missing(&mut self, missing: &[&str], range: TextRange, what: &str) {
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

    /// A call's arguments against the callee's declared parameter types.
    pub(super) fn check_arguments(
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
    pub(super) fn check_value(&mut self, value: &Type, slot: &Type, node: &SyntaxNode, what: &str) {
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
}
