// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{
    ast::{Exp, UnpackKind},
    refinement::{
        Refine,
        utils::{peek, peek_mut},
    },
};

use move_symbol_pool::Symbol;

pub fn refine(exp: &mut Exp) -> bool {
    ReconstructMatch.refine(exp)
}

// -------------------------------------------------------------------------------------------------
// Refinement
//
// Promote a `Switch` to a `Match` when at least one arm's body begins with an `UnpackVariant`
// for the arm's variant - that's the source-level pattern bindings showing through, and we want
// them inside the match arm's pattern:
//
//     match (e) {
//         Variant => {
//             let Variant { f: x } = e;
//             ... body ...
//         },
//     }
//
// becomes:
//
//     match (e) {
//         Variant { f: x } => { ... body ... },
//     }
//
// Per arm, only the leading unpack is lifted (later unpacks - e.g. a `&` ref-unpack followed
// by a value unpack of the original scrutinee - stay in the body). An arm whose body doesn't
// start with a matching unpack contributes an empty pattern. We only convert when *some* arm
// has fields to lift; a Switch with nothing to recover stays as `Switch`.

struct ReconstructMatch;

impl Refine for ReconstructMatch {
    fn refine_custom(&mut self, exp: &mut Exp) -> bool {
        let Exp::Switch(subject, enum_ty, arms) = exp else {
            return false;
        };
        // VariantSwitch observes an immutable reference. A matching tag alone
        // says nothing about the operand of a later unpack. Only lift a direct
        // read of that same reference here. More complex alias/ownership cases
        // must go through enum_unpack_patterns, including on later iterations.
        let Exp::Variable(subject) = peek(subject) else {
            return false;
        };
        let mut found = false;
        for (variant, body) in arms.iter() {
            let head = match peek(body) {
                Exp::Seq(items) => items.first().map(peek),
                e => Some(e),
            };
            if let Some(Exp::UnpackVariant(kind, (ty, tag), _, operand)) = head {
                if kind != &UnpackKind::ImmRef
                    || ty.to_string() != enum_ty.to_string()
                    || tag != variant
                    || !matches!(peek(operand), Exp::Variable(n) if n == subject)
                {
                    return false;
                }
                found = true;
            }
        }
        if !found {
            return false;
        }
        exp.map_mut(|e| {
            let Exp::Switch(scrutinee, enum_, arms) = e else {
                unreachable!()
            };
            let arms = arms
                .into_iter()
                .map(|(variant, mut body)| {
                    let fields = take_leading_unpack(&mut body, variant).unwrap_or_default();
                    (Some(variant), fields, body)
                })
                .collect();
            Exp::Match(scrutinee, enum_, arms)
        });
        true
    }
}

// -------------------------------------------------------------------------------------------------
// Helpers

/// If `body` starts with an `UnpackVariant` of `arm_variant`, remove it and return its field
/// bindings. The body either becomes the empty `Seq` (when the unpack *was* the whole body)
/// or loses just its leading statement (when the unpack sat at the head of a `Seq`). Peeks
/// through `Block` wrappers around both the body and the first Seq item.
fn take_leading_unpack(body: &mut Exp, arm_variant: Symbol) -> Option<Vec<(Symbol, String)>> {
    let inner = peek_mut(body);
    match inner {
        Exp::UnpackVariant(_, (_, v), _, _) if *v == arm_variant => {
            let Exp::UnpackVariant(_, _, fields, _) = std::mem::replace(inner, Exp::Seq(vec![]))
            else {
                unreachable!()
            };
            Some(fields)
        }
        Exp::Seq(items) if matches!(items.first().map(peek), Some(Exp::UnpackVariant(_, (_, v), _, _)) if *v == arm_variant) =>
        {
            // The unpack itself may be wrapped in `Block` (every lowered basic block is).
            // Strip the wrapper before destructuring.
            let raw = items.remove(0);
            let Exp::UnpackVariant(_, _, fields, _) = crate::refinement::utils::unwrap_block(raw)
            else {
                unreachable!()
            };
            Some(fields)
        }
        _ => None,
    }
}
