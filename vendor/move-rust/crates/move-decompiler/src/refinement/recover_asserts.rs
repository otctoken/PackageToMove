// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{
    ast::{CallTarget, Exp, ModuleRef},
    refinement::{
        Refine, flatten_seq, negate_comparison,
        utils::{always_terminates, negate},
    },
};
use move_binary_format::normalized::Bytecode;
use move_core_types::runtime_value::MoveValue;
use move_symbol_pool::Symbol;
use std::collections::BTreeSet;

// Recognize the `assert!` idiom in structured output. Two empty-arm shapes:
//
//   - `if (cond) { } else { abort code }`        ->  `assert!(cond, code)`
//   - `if (cond) { abort code }` (no/empty else) ->  `assert!(!cond, code)`
//
// The non-empty-arm variants (`if (cond) { rest } else { abort code }` and its mirror)
// are not handled here - `simplify_if` hoists `rest` out first, leaving an empty-arm
// shape that this pass then collapses. Keeping the assert recovery scoped to the
// empty-arm forms means it's a pure pattern-match: no AST shape manipulation, just a
// node-for-node rewrite.

pub fn refine(exp: &mut Exp) -> bool {
    RecoverAsserts.refine(exp)
}

struct RecoverAsserts;

impl Refine for RecoverAsserts {
    fn refine_custom(&mut self, exp: &mut Exp) -> bool {
        let Exp::IfElse(cond, then_b, else_b) = exp else {
            return false;
        };

        // `if (cond) { } else { abort code }` - the natural shape from a `!cond` test that
        // branches to abort on failure. Pull `cond` and `code` verbatim.
        if is_empty(then_b)
            && let Some(else_inner) = else_b.as_ref().as_ref()
            && let Exp::Abort(code) = else_inner
        {
            *exp = assert_call(cond.as_ref().clone(), (**code).clone());
            return true;
        }

        // `if (cond) { abort code }` (or empty-else equivalent) - the negation of the above.
        // Wrap `cond` in `!` (or strip an existing `!`) so the recovered assertion reads in
        // the same direction.
        let else_is_empty_or_missing = else_b.as_ref().as_ref().is_none_or(is_empty);
        if else_is_empty_or_missing && let Exp::Abort(code) = then_b.as_ref() {
            let mut negated = cond.as_ref().clone();
            negate(&mut negated);
            *exp = assert_call(negated, (**code).clone());
            return true;
        }

        false
    }
}

// ------------------------------------------------------------------------------------------------
// Helpers

fn assert_call(cond: Exp, code: Exp) -> Exp {
    Exp::Call(
        CallTarget {
            module: ModuleRef::Builtin,
            function: Symbol::from("assert!"),
            type_arguments: vec![],
        },
        vec![cond, code],
    )
}

fn is_empty(exp: &Exp) -> bool {
    matches!(exp, Exp::Seq(items) if items.is_empty())
}

// The compiler lowers an assertion to BrFalse failure; Branch success;
// [MoveLoc; Pop]*; load code; Abort. An abort path may need to dispose of
// live references. Keep those statements in the lazy error argument, never
// evaluate them on success and never discard the computation producing a value.
struct GuardedAborts(BTreeSet<(u64, Vec<String>)>);

pub(crate) fn recover_guarded_aborts(exp: &mut Exp, code: &[Bytecode<Symbol>]) {
    use Bytecode as B;
    let mut guards = GuardedAborts(BTreeSet::new());
    for (pc, pair) in code.windows(2).enumerate() {
        let [B::BrFalse(failure), B::Branch(success)] = pair else {
            continue;
        };
        if usize::from(*failure) != pc + 2 {
            continue;
        }
        let Some([drops @ .., load, B::Abort]) = code.get(pc + 2..usize::from(*success)) else {
            continue;
        };
        let value = match load {
            B::LdU64(n) => *n,
            B::LdConst(c) => {
                let Ok(bytes) = c.data.as_slice().try_into() else {
                    continue;
                };
                u64::from_le_bytes(bytes)
            }
            _ => continue,
        };
        let mut names = vec![];
        let mut rest = drops;
        while let [B::MoveLoc(i), B::Pop, tail @ ..] = rest {
            names.push(format!("l{i}"));
            rest = tail;
        }
        if rest.is_empty() {
            guards.0.insert((value, names));
        }
    }
    if !guards.0.is_empty() {
        while guards.refine(exp) {}
        while flatten_seq::refine(exp) {}
        while negate_comparison::refine(exp) {}
    }
}

impl GuardedAborts {
    fn error_argument(&self, failure: &[Exp]) -> Option<Exp> {
        let [drops @ .., Exp::Abort(code)] = failure else {
            return None;
        };
        let value = match code.as_ref() {
            Exp::Value(MoveValue::U64(n)) => *n,
            Exp::Constant(c) => u64::from_le_bytes(c.data.as_slice().try_into().ok()?),
            _ => return None,
        };
        let mut names = vec![];
        for drop in drops {
            let Exp::LetBind(lhs, operand) = drop else {
                return None;
            };
            let Exp::Variable(name) = operand.as_ref() else {
                return None;
            };
            if !lhs.is_empty() {
                return None;
            }
            names.push(name.clone());
        }
        if !self.0.contains(&(value, names)) {
            return None;
        }
        let code = (**code).clone();
        if drops.is_empty() {
            return Some(code);
        }
        let mut block = drops.to_vec();
        block.push(code);
        Some(Exp::Seq(block))
    }
}

impl Refine for GuardedAborts {
    fn refine_custom(&mut self, exp: &mut Exp) -> bool {
        // if (failed) { drop references; abort code }; rest
        if let Exp::IfElse(cond, fail, alt) = exp
            && alt.is_none()
            && let Exp::Seq(items) = fail.as_ref()
            && let Some(error) = self.error_argument(items)
        {
            let mut success = (**cond).clone();
            negate(&mut success);
            *exp = assert_call(success, error);
            return true;
        }
        // if (ok) { return ... }; drop references; abort code
        // Fall-through from the success arm would change the behavior.
        let Exp::Seq(items) = exp else { return false };
        let Some(i) = items.iter().rposition(|e| matches!(e, Exp::IfElse(..))) else {
            return false;
        };
        let Exp::IfElse(_, body, alt) = &items[i] else {
            unreachable!()
        };
        if alt.is_some() || !always_terminates(body) {
            return false;
        }
        let Some(error) = self.error_argument(&items[i + 1..]) else {
            return false;
        };
        items.truncate(i + 1);
        let Exp::IfElse(cond, body, _) = items.pop().unwrap() else {
            unreachable!()
        };
        items.push(assert_call(*cond, error));
        items.push(*body);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Bytecode as B;

    fn fixture(success: Exp, drop: Exp) -> Exp {
        Exp::Seq(vec![
            Exp::IfElse(
                Box::new(Exp::Variable("ok".into())),
                Box::new(success),
                Box::new(None),
            ),
            Exp::LetBind(vec![], Box::new(drop)),
            Exp::Abort(Box::new(Exp::Value(MoveValue::U64(9)))),
        ])
    }

    fn guard() -> Vec<Bytecode<Symbol>> {
        vec![
            B::BrFalse(2),
            B::Branch(6),
            B::MoveLoc(1),
            B::Pop,
            B::LdU64(9),
            B::Abort,
            B::Ret,
        ]
    }

    #[test]
    fn terminal_guard_keeps_reference_cleanup_in_lazy_argument() {
        let mut exp = fixture(Exp::Return(vec![]), Exp::Variable("l1".into()));
        recover_guarded_aborts(&mut exp, &guard());
        let Exp::Seq(items) = exp else { panic!() };
        let [Exp::Call(target, args), Exp::Return(_)] = &items[..] else {
            panic!()
        };
        assert_eq!(target.function.as_str(), "assert!");
        let [Exp::Variable(cond), Exp::Seq(fail)] = &args[..] else {
            panic!()
        };
        assert_eq!(cond, "ok");
        assert!(
            matches!(&fail[..], [Exp::LetBind(_, v), Exp::Value(MoveValue::U64(9))]
            if matches!(v.as_ref(), Exp::Variable(n) if n == "l1"))
        );
    }

    #[test]
    fn fallthrough_and_unrelated_cleanup_do_not_form_assertions() {
        for mut exp in [
            fixture(Exp::Variable("x".into()), Exp::Variable("l1".into())),
            fixture(Exp::Return(vec![]), Exp::Variable("l0".into())),
            fixture(
                Exp::Return(vec![]),
                assert_call(Exp::Variable("ok".into()), Exp::Variable("err".into())),
            ),
        ] {
            recover_guarded_aborts(&mut exp, &guard());
            assert!(matches!(exp, Exp::Seq(items) if matches!(&items[..],
                [Exp::IfElse(..), Exp::LetBind(..), Exp::Abort(_)])));
        }
    }
}
