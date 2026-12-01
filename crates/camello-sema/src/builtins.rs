//! What sema knows about perl's builtins, by name.
//!
//! The parser keeps its own table of argument shapes (`grammar/builtins.rs`);
//! this is the other half, what a call to one of them means for the value and
//! the control flow around it. Only the sets more than one place asks about
//! are here. A builtin with one reading of its own (`bless`, `scalar`,
//! `wantarray`, `defined`) is answered where that reading is.

use crate::types::Type;

/// What a builtin gives back in scalar context.
///
/// Derived from the argument-shape table the parser already keeps
/// (`grammar/builtins.rs`) and extended with a return column, which is the
/// only thing the checker needed from it. Only the ones whose answer is worth
/// having are listed; anything else is `Unknown` and silent.
pub(crate) fn return_type(name: &str) -> Option<Type> {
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

/// The list operators that hand back a list made from their arguments: the
/// shape of `map`, `grep`, `sort` and `reverse` is read off what they were
/// given, not off a callee.
pub(crate) fn transforms_list(name: &str) -> bool {
    matches!(name, "map" | "grep" | "sort" | "reverse")
}

/// `keys` and `values`, whose list-context answer is the hash's own.
pub(crate) fn enumerates_hash(name: &str) -> bool {
    matches!(name, "keys" | "values")
}

/// A call that control does not come back from: `return`, `die`, `exit`,
/// `goto`, and the exception raisers written as barewords (`croak`,
/// `confess`, `throw`), which are not builtins but leave the same way.
pub(crate) fn leaves(name: &str) -> bool {
    matches!(
        name,
        "return" | "die" | "croak" | "confess" | "throw" | "exit" | "goto"
    )
}

/// The ones among [`leaves`] that hand the call on to the caller rather than
/// abandoning it: `return`, and the `goto &sub` that tail-calls.
pub(crate) fn hands_on(name: &str) -> bool {
    matches!(name, "return" | "goto")
}

/// `shift` and `pop`, which take one element from an array and, without an
/// argument inside a sub, from `@_`.
pub(crate) fn takes_from_array(name: &str) -> bool {
    matches!(name, "shift" | "pop")
}
