// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

//! Recover a single source match from tag inspection followed by repeated
//! reference/value unpacks. Move permits variant destructuring only in patterns.
//! Only handle straight-line arms whose enum aliases are otherwise unused. Do
//! not invent wildcard aborts or erase reads/writes to make a program compile.
use super::{Refine, liveness::{referenced_names, NameCounts}, utils::{peek, peek_mut}};
use crate::ast::{Exp, UnpackKind};
use move_stackless_bytecode_2::ast::DataOp;
use std::collections::{BTreeMap, BTreeSet};

type Aliases = BTreeMap<String, String>;
fn identity(e: &Exp, aliases: &Aliases) -> Option<String> {
    match peek(e) {
        Exp::Variable(n) => Some(aliases.get(n).unwrap_or(n).clone()),
        Exp::Borrow(_, e) => identity(e, aliases),
        Exp::Data { op: DataOp::FreezeRef, args } if args.len() == 1 => identity(&args[0], aliases),
        _ => None,
    }
}
fn rank(k: &UnpackKind) -> u8 {
    match k { UnpackKind::ImmRef => 0, UnpackKind::MutRef => 1, UnpackKind::Value => 2 }
}
fn statements(e: &Exp) -> Vec<Exp> {
    match peek(e) {
        Exp::Seq(es) => es.iter().flat_map(statements).collect(),
        e => vec![e.clone()],
    }
}
fn discarded(e: &Exp) -> Option<&Exp> {
    match peek(e) {
        Exp::LetBind(ns, rhs) if ns.is_empty() || ns.iter().all(|n| n == "_") => Some(rhs),
        _ => None,
    }
}

// A nested struct pattern can lower to an immutable variant unpack, a
// sequence of discarded field borrows, then a by-value unpack of the same
// variant. These projections produce references only. Never treat a field
// read, a mutable/vector borrow, or a call as a discarded projection.
fn strip_pattern_projections(body: &mut Vec<Exp>) {
    let Some(start) = body.iter().position(|s| matches!(s, Exp::UnpackVariant(..))) else {
        return;
    };
    let Exp::UnpackVariant(UnpackKind::ImmRef, _, fields, _) = &body[start] else {
        return;
    };
    let mut refs: BTreeSet<_> = fields.iter().map(|(_, n)| n.clone()).collect();
    let mut projected = false;
    for end in start + 1..body.len() {
        // The caller already checked the subject, enum and tag of every
        // unpack. Only erase this prefix if no binding can escape it.
        if matches!(body[end], Exp::UnpackVariant(UnpackKind::Value, ..)) {
            if projected
                && body[..start]
                    .iter()
                    .chain(&body[end..])
                    .all(|s| referenced_names(s).is_disjoint(&refs))
            {
                body.drain(start + 1..end);
            }
            return;
        }
        let Exp::LetBind(names, rhs) = &body[end] else {
            return;
        };
        let mut source = peek(rhs);
        while let Exp::Data {
            op: DataOp::ImmBorrowField(_),
            args,
        } = source
        {
            let [base] = args.as_slice() else { return };
            projected = true;
            source = peek(base);
        }
        let Exp::Variable(base) = source else { return };
        if !refs.contains(base) {
            return;
        }
        match names.as_slice() {
            [] => (),
            [name] if name == "_" => (),
            [name] if refs.insert(name.clone()) => (),
            _ => return,
        }
    }
}

fn recover(e: &mut Exp, aliases: &Aliases) -> bool {
    let e = peek_mut(e);
    match e {
        Exp::LetBind(_, rhs) | Exp::Assign(_, rhs) | Exp::Abort(rhs) | Exp::Borrow(_, rhs) => {
            return recover(rhs, aliases);
        }
        Exp::Primitive { args, .. } | Exp::Data { args, .. } | Exp::Call(_, args) | Exp::Return(args) => {
            // A preceding effectful argument may have reassigned one of the aliases.
            // Keep the switch at its original evaluation point inside the enclosing operator.
            for arg in args {
                if recover(arg, aliases) {
                    return true;
                }
                if !matches!(peek(arg), Exp::Constant(_) | Exp::Value(_) | Exp::Variable(_)) {
                    break;
                }
            }
            return false;
        }
        Exp::IfElse(test, _, _) => return recover(test, aliases),
        _ => {}
    }
    let Exp::Switch(subject, ty, arms) = e else { return false; };
    let Some(root) = identity(subject, aliases) else { return false; };
    let mut bodies: Vec<_> = arms.iter().map(|(_, b)| statements(b)).collect();
    let mut selected: Option<(u8, Exp)> = None;
    for ((variant, _), body) in arms.iter().zip(&bodies) {
        for stmt in body {
            if let Exp::UnpackVariant(kind, (enum_ty, v), _, operand) = stmt {
                if enum_ty.to_string() != ty.to_string() || v != variant || identity(operand, aliases) != Some(root.clone()) {
                    return false;
                }
                if selected.as_ref().is_none_or(|(r, _)| rank(kind) > *r) {
                    selected = Some((rank(kind), *operand.clone()));
                }
            } else if let Some(rhs) = discarded(stmt) {
                if identity(rhs, aliases) == Some(root.clone()) { continue; }
                if referenced_names(stmt).iter().any(|n| aliases.get(n).unwrap_or(n) == &root) { return false; }
            } else if referenced_names(stmt).iter().any(|n| aliases.get(n).unwrap_or(n) == &root) {
                return false;
            }
        }
    }
    let Some((mode, operand)) = selected else { return false; };
    let mut new_arms = vec![];
    let mut tag_only = vec![];
    for ((variant, _), body) in arms.iter().zip(&mut bodies) {
        strip_pattern_projections(body);
        let best = body.iter().filter_map(|s| match s {
            Exp::UnpackVariant(k, _, fs, _) => Some((rank(k), fs)), _ => None,
        }).max_by_key(|(r, _)| *r);
        let pattern = best.map(|(_, fs)| fs.clone()).unwrap_or_default();
        let mut dead = BTreeSet::new();
        let mut rewritten = vec![];
        let mut value_unpacks = 0;
        for stmt in body.iter() {
            if let Exp::UnpackVariant(k, _, fs, _) = stmt {
                value_unpacks += usize::from(*k == UnpackKind::Value);
                if value_unpacks > 1 { return false; }
                for (field, name) in fs {
                    let used = body.iter().any(|other| {
                        !matches!(other, Exp::UnpackVariant(..))
                            && !discarded(other).is_some_and(|rhs| matches!(peek(rhs), Exp::Variable(n) if n == name))
                            && referenced_names(other).contains(name)
                    });
                    if !used { dead.insert(name.clone()); continue; }
                    // A stronger pattern would change the type of a used binding.
                    // Leave these harder cases untouched instead of adding freezes.
                    if rank(k) != mode { return false; }
                    let Some((_, binding)) = pattern.iter().find(|(f, _)| f == field) else { return false; };
                    if binding != name {
                        rewritten.push(Exp::LetBind(vec![name.clone()], Box::new(Exp::Variable(binding.clone()))));
                    }
                }
            } else { rewritten.push(stmt.clone()); }
        }
        rewritten.retain(|s| {
            let Some(rhs) = discarded(s) else { return true; };
            identity(rhs, aliases) != Some(root.clone())
                && !matches!(peek(rhs), Exp::Variable(n) if dead.contains(n))
        });
        if best.is_none() { tag_only.push(new_arms.len()); }
        new_arms.push((Some(*variant), pattern, Exp::Seq(rewritten)));
    }
    // A full variant jump table is exhaustive. When exactly one arm never
    // unpacked the subject, its complement is an exact wildcard. Spelling
    // that arm as a constructor causes Move to emit an extra value unpack.
    if let [index] = tag_only.as_slice() {
        let (_, fields, body) = new_arms.remove(*index);
        new_arms.push((None, fields, body));
    }
    *e = Exp::Match(Box::new(operand), ty.clone(), new_arms);
    true
}

struct Recover;
impl Refine for Recover {
    fn refine_custom(&mut self, e: &mut Exp) -> bool {
        let Exp::Seq(es) = e else { return false; };
        let mut aliases = Aliases::new();
        for stmt in es {
            if recover(stmt, &aliases) { return true; }
            match peek(stmt) {
                Exp::LetBind(ns, rhs) if ns.len() == 1 => {
                    let name = ns[0].clone();
                    let root = identity(rhs, &aliases);
                    if aliases.contains_key(&name) || aliases.values().any(|r| r == &name) { aliases.clear(); }
                    if let Some(root) = root { aliases.insert(name, root); }
                    else { aliases.remove(&name); }
                }
                // Do not carry aliases across writes or other control flow.
                _ => aliases.clear(),
            }
        }
        false
    }
}
pub fn refine(e: &mut Exp) -> bool {
    if !Recover.refine(e) { return false; }
    // A value match generates its own tag borrow. After recovery, an unused
    // `let tag = &local` would otherwise compile to an extra BorrowLoc + Pop.
    // Remove only this pure local borrow; keep freezes/calls/effectful operands.
    struct Prune(NameCounts);
    impl Refine for Prune {
        fn refine_custom(&mut self, e: &mut Exp) -> bool {
            let Exp::LetBind(ns, rhs) = e else { return false; };
            if ns.len() != 1 || self.0.reads(&ns[0]) + self.0.assigns(&ns[0]) + self.0.mut_borrows(&ns[0]) != 0 {
                return false;
            }
            if !matches!(rhs.as_ref(), Exp::Borrow(_, inner) if matches!(inner.as_ref(), Exp::Variable(_))) {
                return false;
            }
            *e = Exp::Seq(vec![]);
            true
        }
    }
    Prune(NameCounts::analyze(e)).refine(e);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::TypeRef;
    use crate::refinement::has_unresolved_unpack;
    use move_symbol_pool::Symbol;
    fn var(n: &str) -> Exp { Exp::Variable(n.into()) }
    fn unpack(kind: UnpackKind, operand: Exp, binding: &str) -> Exp {
        Exp::UnpackVariant(kind, (TypeRef::Aliased(Symbol::from("E")), Symbol::from("Some")),
            vec![(Symbol::from("value"), binding.into())], Box::new(operand))
    }
    fn fixture(other_operand: &str, use_borrow: bool) -> Exp {
        let mut arm = vec![unpack(UnpackKind::ImmRef, var("tag"), "borrowed")];
        arm.push(if use_borrow { Exp::LetBind(vec!["saved".into()], Box::new(var("borrowed"))) }
            else { Exp::LetBind(vec![], Box::new(var("borrowed"))) });
        arm.push(unpack(UnpackKind::Value, var(other_operand), "owned"));
        arm.push(Exp::Return(vec![var("owned")]));
        Exp::Seq(vec![
            Exp::LetBind(vec!["tag".into()], Box::new(Exp::Borrow(false, Box::new(var("v"))))),
            Exp::Switch(Box::new(var("tag")), TypeRef::Aliased(Symbol::from("E")),
                vec![(Symbol::from("Some"), Exp::Seq(arm))]),
        ])
    }

    // Model the compiler's &payload.amount and Pop before moving the payload.
    fn field(base: Exp, mutable: bool) -> Exp {
        use move_binary_format::{
            file_format::AbilitySet,
            normalized::{Field, FieldRef, Fields, ModuleId, Struct, Type},
        };
        use move_core_types::account_address::AccountAddress;
        use std::rc::Rc;
        let name = Symbol::from("amount");
        let field = Rc::new(Field { name, type_: Type::U64 });
        let projection = Box::new(FieldRef {
            struct_: Rc::new(Struct {
                defining_module: ModuleId {
                    address: AccountAddress::ZERO,
                    name: Symbol::from("m"),
                },
                name: Symbol::from("Payload"),
                abilities: AbilitySet::EMPTY,
                type_parameters: vec![],
                fields: Fields([(name, field.clone())].into_iter().collect()),
            }),
            field,
            instantiation: Rc::default(),
        });
        let op = if mutable {
            DataOp::MutBorrowField(projection)
        } else {
            DataOp::ImmBorrowField(projection)
        };
        Exp::Data { op, args: vec![base] }
    }

    fn nested_pattern(subject: &str, projection: Exp) -> Exp {
        let mut e = fixture(subject, true);
        let Exp::Seq(seq) = &mut e else { unreachable!() };
        let Exp::Switch(_, _, arms) = &mut seq[1] else { unreachable!() };
        let Exp::Seq(arm) = &mut arms[0].1 else { unreachable!() };
        arm.insert(2, Exp::LetBind(vec![], Box::new(projection)));
        e
    }

    #[test]
    fn nested_pattern_discards_only_unused_immutable_projections() {
        let mut e = nested_pattern("v", field(var("saved"), false));
        assert!(refine(&mut e));
        assert!(!has_unresolved_unpack(&mut e));
        let Exp::Seq(seq) = &e else { unreachable!() };
        let Exp::Match(subject, _, arms) = &seq[1] else { unreachable!() };
        assert!(matches!(&**subject, Exp::Variable(n) if n == "v"));
        assert_eq!(arms[0].1[0].1, "owned");
        let Exp::Seq(arm) = &arms[0].2 else { unreachable!() };
        assert!(matches!(arm.as_slice(), [Exp::Return(_)]));
    }

    #[test]
    fn nested_pattern_keeps_reads_mutable_borrows_and_other_operands() {
        let project = || field(var("saved"), false);
        let read = Exp::Data { op: DataOp::ReadRef, args: vec![project()] };
        let call = Exp::Call(
            crate::ast::CallTarget {
                module: crate::ast::ModuleRef::Aliased(Symbol::from("m")),
                function: Symbol::from("use_field"),
                type_arguments: vec![],
            },
            vec![project()],
        );
        for mut e in [
            nested_pattern("v", read),
            nested_pattern("v", call),
            nested_pattern("v", field(var("saved"), true)),
            nested_pattern("v", field(var("unrelated"), false)),
            nested_pattern("other", project()),
        ] {
            assert!(!refine(&mut e));
            assert!(has_unresolved_unpack(&mut e));
        }
    }

    #[test]
    fn nested_pattern_does_not_remove_an_escaping_alias() {
        let mut e = nested_pattern("v", field(var("saved"), false));
        let Exp::Seq(seq) = &mut e else { unreachable!() };
        let Exp::Switch(_, _, arms) = &mut seq[1] else { unreachable!() };
        let Exp::Seq(arm) = &mut arms[0].1 else { unreachable!() };
        *arm.last_mut().unwrap() = Exp::Return(vec![var("saved"), var("owned")]);
        assert!(!refine(&mut e));
    }

    #[test]
    fn borrowed_tag_and_owned_unpack_become_one_match_without_new_abort() {
        let mut e = fixture("v", false);
        assert!(refine(&mut e));
        let Exp::Seq(es) = e else { panic!() };
        assert!(matches!(&es[0], Exp::Seq(items) if items.is_empty()), "Remove only the obsolete tag borrow");
        let Exp::Match(subject, _, arms) = &es[1] else { panic!() };
        assert!(matches!(subject.as_ref(), Exp::Variable(n) if n == "v"));
        assert_eq!(arms[0].1[0].1, "owned");
        let Exp::Seq(body) = &arms[0].2 else { panic!() };
        assert_eq!(body.len(), 1);
        assert!(matches!(body[0], Exp::Return(_)));
    }
    #[test]
    fn never_lift_an_unpack_of_a_different_enum_value() {
        let mut e = fixture("other", false);
        assert!(!refine(&mut e));
    }
    #[test]
    fn match_inside_negated_return_preserves_the_operator_and_owned_binding() {
        use move_stackless_bytecode_2::ast::PrimitiveOp;
        let mut e = fixture("v", false);
        let Exp::Seq(items) = &mut e else { panic!() };
        let mut switch = items.pop().unwrap();
        let Exp::Switch(_, _, arms) = &mut switch else { panic!() };
        let Exp::Seq(body) = &mut arms[0].1 else { panic!() };
        *body.last_mut().unwrap() = var("owned");
        items.push(Exp::Return(vec![Exp::Primitive {
            op: PrimitiveOp::Not,
            args: vec![switch],
        }]));
        assert!(refine(&mut e));
        let Exp::Seq(items) = e else { panic!() };
        let Exp::Return(values) = &items[1] else { panic!() };
        let Exp::Primitive { op: PrimitiveOp::Not, args } = &values[0] else { panic!() };
        assert!(matches!(&args[0], Exp::Match(subject, _, _) if matches!(subject.as_ref(), Exp::Variable(n) if n == "v")));
    }
    #[test]
    fn never_reuse_an_alias_after_a_sibling_operand_reassigns_it() {
        let mut e = fixture("v", false);
        let Exp::Seq(items) = &mut e else { panic!() };
        let switch = items.pop().unwrap();
        let replace_tag = Exp::Assign(vec!["tag".into()], Box::new(var("another_tag")));
        items.push(Exp::Return(vec![replace_tag, switch]));
        assert!(!refine(&mut e));
    }
    #[test]
    fn never_change_the_type_of_a_used_reference_binding() {
        let mut e = fixture("v", true);
        assert!(!refine(&mut e));
    }
    #[test]
    fn never_consume_the_enum_when_an_arm_still_uses_it() {
        let mut e = fixture("v", false);
        let Exp::Seq(es) = &mut e else { panic!() };
        let Exp::Switch(_, _, arms) = &mut es[1] else { panic!() };
        let Exp::Seq(body) = &mut arms[0].1 else { panic!() };
        body.push(Exp::Return(vec![var("v")]));
        assert!(!refine(&mut e));
    }
}
