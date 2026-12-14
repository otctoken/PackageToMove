// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::ast::Exp;

mod bool_if_simplify;
mod collapse_let_usage;
mod collect_uses;
mod dedupe_freeze;
mod enum_unpack_patterns;
mod exhaustive_guard_pair;
mod flatten_seq;
mod fuse_let;
mod hoist_arm_assignments;
mod hoist_dual_continue;
mod hoist_tail_continue;
mod inline_immutable_alias;
mod introduce_while;
mod lift_terminating_arm;
mod liveness;
mod loop_to_seq;
mod negate_comparison;
mod reconstruct_match;
mod recover_asserts;
mod remove_trailing_continue;
mod remove_trailing_return;
mod simplify_if;
mod sink_declare;
mod strip_loop_labels;
mod swap_continue_break;
mod swap_continue_break_else;
mod swap_continue_fallthrough;
mod utils;

pub use collect_uses::collect_uses;
pub use liveness::collect_local_names;
pub(crate) use recover_asserts::recover_guarded_aborts;

pub type Refinement = fn(&mut Exp) -> bool;

// Standalone variant destructuring cannot be rendered as a Move let binding.
// Use the exhaustive AST traversal here, before either source view is emitted.
pub(crate) fn has_unresolved_unpack(code: &mut Exp) -> bool {
    struct Check;
    impl Refine for Check {
        fn refine_custom(&mut self, exp: &mut Exp) -> bool {
            matches!(exp, Exp::UnpackVariant(..))
        }
    }
    Check.refine(code)
}

const REFINEMENTS: &[Refinement] = &[
    flatten_seq::refine,
    exhaustive_guard_pair::refine,
    fuse_let::refine,
    hoist_arm_assignments::refine,
    lift_terminating_arm::refine,
    hoist_dual_continue::refine,
    hoist_tail_continue::refine,
    introduce_while::refine,
    loop_to_seq::refine,
    enum_unpack_patterns::refine,
    reconstruct_match::refine,
    // Strip spurious trailing `continue`/`return` markers first - they're structurer
    // artifacts that would otherwise make `simplify_if`'s `always_terminates` predicate
    // fire on arms whose true Move-level shape doesn't actually terminate.
    remove_trailing_continue::refine,
    remove_trailing_return::refine,
    dedupe_freeze::refine,
    // Leave literal-first comparisons in bytecode order. Exchanging operands
    // changes both their load order and the comparison opcode on rebuild.
    negate_comparison::refine,
    simplify_if::refine,
    bool_if_simplify::refine,
    // Run after `simplify_if` so empty-arm drops and other if-shape rewrites have happened;
    // the sink decision uses the post-rewrite use counts.
    sink_declare::refine,
    recover_asserts::refine,
    // Run after `recover_asserts` so `assert!(...)` calls are identifiable; the pass drops
    // wrappers whose guards are implied by previous asserts, freeing the synthetic `__cN`
    // locals for later inlining.
    strip_loop_labels::refine,
    swap_continue_break::refine,
    swap_continue_break_else::refine,
    swap_continue_fallthrough::refine,
    inline_immutable_alias::refine,
];

// -------------------------------------------------------------------------------------------------
// Public Interface

pub fn refine(exp: &mut Exp, scalar_names: &std::collections::HashSet<String>) {
    let mut changed = true;
    while changed {
        changed = false;
        for r in REFINEMENTS {
            changed |= r(exp);
        }
        changed |= collapse_let_usage::refine(exp, scalar_names);
    }
    // NMG reaching predicates are total Boolean formulas. An atom for a block
    // not visited on this path is a don't-care, masked by that block's reaching
    // condition. Materialize ONLY these synthetic flags, never bytecode locals,
    // so Move's definite-assignment checker can type-check cross-scope guards.
    // Run after rewrites so scope sinking cannot undo the initialization.
    ConditionFlags.refine(exp);
    while flatten_seq::refine(exp) {}
}

struct ConditionFlags;
impl Refine for ConditionFlags {
    fn refine_custom(&mut self, exp: &mut Exp) -> bool {
        let Exp::Declare(names) = exp else {
            return false;
        };
        let (flags, locals): (Vec<_>, Vec<_>) = names.iter().cloned().partition(|name| {
            crate::structuring::predicates::cond_block_from_name(move_symbol_pool::Symbol::from(
                name.as_str(),
            ))
            .is_some()
        });
        if flags.is_empty() {
            return false;
        }
        let mut items = vec![];
        if !locals.is_empty() {
            items.push(Exp::Declare(locals));
        }
        items.extend(flags.into_iter().map(|name| {
            Exp::LetBind(
                vec![name],
                Box::new(Exp::Value(move_core_types::runtime_value::MoveValue::Bool(
                    false,
                ))),
            )
        }));
        *exp = Exp::Seq(items);
        true
    }
}

// -------------------------------------------------------------------------------------------------
// Refinmenet Traint

trait Refine {
    fn refine(&mut self, exp: &mut Exp) -> bool {
        macro_rules! or {
            ($e:expr, $($rest:expr),+) => { {
                    let e = $e;
                    let es = or!($($rest),+);
                    e || es
                }
            };
            ($e:expr) => {
                $e
            };
        }

        use Exp as E;
        if self.refine_custom(exp) {
            return true;
        }
        match exp {
            E::Loop(_, e) => self.refine(e),
            E::Seq(es) => self.refine_seq(es),
            E::While(_, e0, e1) => {
                or!(self.refine(e0), self.refine(e1))
            }
            E::IfElse(e0, e1, e2) => {
                or!(
                    self.refine(e0),
                    self.refine(e1),
                    (**e2).as_mut().map(|e| self.refine(e)).unwrap_or(false)
                )
            }
            E::Switch(e, _, es) => {
                let mut changed = self.refine(e);
                for (_, e) in es.iter_mut() {
                    changed |= self.refine(e);
                }
                changed
            }
            E::Match(e, _, es) => {
                let mut changed = self.refine(e);
                for (_, _, e) in es.iter_mut() {
                    changed |= self.refine(e);
                }
                changed
            }
            E::MatchLit(e, arms) => {
                let mut changed = self.refine(e);
                for (_, body) in arms.iter_mut() {
                    changed |= self.refine(body);
                }
                changed
            }
            E::Return(es) => self.refine_seq(es),
            E::Assign(_, e) => self.refine(e),
            E::LetBind(_, e) => self.refine(e),
            E::Declare(_) => false,
            E::Call(_, es) => self.refine_seq(es),
            E::Abort(e) => self.refine(e),
            E::Primitive { op: _, args } => self.refine_seq(args),
            E::Data { op: _, args } => self.refine_seq(args),
            E::Borrow(_, e) => self.refine(e),
            E::Break(_) => false,
            E::Continue(_) => false,
            E::Value(_) => false,
            E::Variable(_) => false,
            E::Constant(_) => false,
            E::VecUnpack(_, e) => self.refine(e),
            E::Unpack(_, _, e) => self.refine(e),
            E::UnpackVariant(_, _, _, e) => self.refine(e),
            E::Block(_, body) => self.refine(body),
            E::Unstructured(nodes) => {
                use crate::ast::UnstructuredNode;
                let mut changed = false;
                for node in nodes.iter_mut() {
                    match node {
                        UnstructuredNode::Labeled(_, body) | UnstructuredNode::Statement(body) => {
                            changed |= self.refine(body);
                        }
                        UnstructuredNode::Goto(_) => {}
                    }
                }
                changed
            }
        }
    }

    fn refine_seq(&mut self, exps: &mut Vec<Exp>) -> bool {
        let mut changed = false;
        for exp in exps.iter_mut() {
            changed |= self.refine(exp);
        }
        changed
    }

    fn refine_custom(&mut self, _exp: &mut Exp) -> bool;
}
