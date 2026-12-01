//! How one type relates to another: what fits a slot, what may be assigned
//! to it, and the families and kinds the answers rest on. Questions about
//! types, not about the flow of the program.

use super::*;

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
pub(super) fn heads_family_of(broad: &Type, narrow: &Type) -> bool {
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
pub(super) fn heads_kind_family_of(broad: &Type, narrow: &Type) -> bool {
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

pub(super) fn is_reference(ty: &Type) -> bool {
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

pub(super) fn is_value(ty: &Type) -> bool {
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
pub(super) fn is_settled(ty: &Type) -> bool {
    is_value(ty) || is_reference(ty) || matches!(ty, Type::Undef | Type::Defined | Type::Value)
}
