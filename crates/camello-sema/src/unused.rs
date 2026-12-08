//! Which of the bindings nothing read are worth a word (`docs/types.md`,
//! DIAG-12).
//!
//! The scope pass knows what was never read and nothing about what it holds.
//! A value held for its destructor is bound so that the destructor runs, and
//! never reading it is the point (DIAG-12d) — which is a question about the
//! value, answered by name where the declaration names its maker and by type
//! where the body pass knows the class. Both answers meet here, once the body
//! pass has run, so the verdict on each binding is made in one place.

use crate::diag::{Code, Diagnostic};
use crate::flow::Held;
use crate::scope::{reports_unused_name, MadeBy, ScopeReport};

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

/// What the scope pass found never read, as diagnostics.
///
/// `guard_classes` names the classes a project holds values of for their
/// destructors, beyond the ones [`GUARD_NAMES`] knows. `held` is what the
/// body pass found assigned a value held for its destructor, and is empty
/// where the body pass did not run.
#[must_use]
pub fn diagnostics(
    scope: &ScopeReport,
    guard_classes: &[String],
    held: &[Held],
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for unread in &scope.unread {
        let binding = &scope.bindings[unread.binding];
        if !reports_unused_name(&binding.name) {
            continue;
        }
        let Some(code) = binding.kind.unused_code() else {
            continue;
        };
        // A parameter says what the sub takes whatever it holds, so only a
        // variable is ever excused for holding a guard.
        if code == Code::UnusedVariable
            && (unread
                .made_by
                .as_ref()
                .is_some_and(|made_by| is_guard_maker(made_by, guard_classes))
                || held.iter().any(|held| held.name == binding.range))
        {
            continue;
        }
        let display = binding.display();
        let message = if code == Code::UnusedParameter {
            format!("`{display}` is taken as a parameter and never read")
        } else {
            format!("`{display}` is declared and never read")
        };
        diagnostics.push(Diagnostic::new(code, binding.range, message));
    }
    diagnostics
}

/// Whether what produced a value names a guard ([`GUARD_NAMES`]).
fn is_guard_maker(made_by: &MadeBy, extra: &[String]) -> bool {
    let is_guard =
        |name: &str| GUARD_NAMES.contains(&name) || extra.iter().any(|guard| guard == name);
    match made_by {
        MadeBy::Class(class) => is_guard(class),
        // `guard { ... }`, `Guard::guard { ... }`, `Scope::Guard::guard(...)`.
        MadeBy::Call(name) => {
            is_guard(name)
                || name
                    .rsplit_once("::")
                    .is_some_and(|(package, _)| is_guard(package))
        }
    }
}
