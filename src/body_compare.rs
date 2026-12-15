//! Conservative, paired symbolic translation validation. No contract execution.
//!
//! This is deliberately NOT a Move semantic-equivalence oracle. It matches every
//! effect/possibly-aborting operation in order, with its resolved operands, and
//! explores both sides of each conditional. Only local shuffling, legal drops,
//! branch layout, total boolean complements and identical constant encodings are
//! abstracted. Gas, dependency implementation and VM resource limits are outside
//! this model. Unsupported instructions or a state budget produce Unverified.
//! Struct and enum constructors retain their type and ordered field values.
use move_binary_format::{
    file_format::JumpTableInner,
    normalized::{Bytecode as B, Function, RcIdentifier, Type},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum V {
    Atom(u32, Vec<usize>),
    Lit(String),
    Cell(usize),
    Expr(String, Vec<V>),
}
fn not(v: V) -> V {
    match v {
        V::Expr(op, mut args) if op == "Not" => args.remove(0),
        V::Lit(s) if s == "Bool:01" => V::Lit("Bool:00".into()),
        V::Lit(s) if s == "Bool:00" => V::Lit("Bool:01".into()),
        v => V::Expr("Not".into(), vec![v]),
    }
}
fn literal(ty: impl std::fmt::Debug, bytes: &[u8]) -> V {
    V::Lit(format!(
        "{ty:?}:{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}
fn cells(v: &V, out: &mut BTreeSet<usize>) {
    match v {
        V::Cell(i) => {
            out.insert(*i);
        }
        V::Atom(_, deps) => out.extend(deps),
        V::Expr(_, vs) => {
            for v in vs {
                cells(v, out)
            }
        }
        _ => (),
    }
}
#[derive(Debug, Clone)]
struct State {
    pc: usize,
    locals: Vec<Option<V>>,
    stack: Vec<V>,
    // A cell's location in this function. Shared cell ids preserve aliasing.
    cell_locals: Vec<usize>,
    variants: Vec<(V, String, String)>,
    // Facts refer to immutable symbolic values, never to a mutable slot name.
    conditions: Vec<(V, bool)>,
}
impl State {
    fn new(f: &Function<RcIdentifier>) -> Self {
        let mut locals = vec![None; f.parameters.len() + f.locals.len()];
        for (i, l) in locals.iter_mut().take(f.parameters.len()).enumerate() {
            *l = Some(V::Atom(i as u32, vec![]));
        }
        Self {
            pc: 0,
            locals,
            stack: vec![],
            cell_locals: vec![],
            variants: vec![],
            conditions: vec![],
        }
    }
    fn args(&mut self, n: usize) -> Result<Vec<V>, String> {
        if self.stack.len() < n {
            return Err("Stack underflow".into());
        }
        Ok(self.stack.split_off(self.stack.len() - n))
    }
    fn value(&self, i: usize) -> Result<V, String> {
        self.locals
            .get(i)
            .and_then(Clone::clone)
            .ok_or_else(|| format!("Unavailable local {i}"))
    }
    fn record_variant(&mut self, reference: V, enum_key: String, tag: String) {
        // A switch on a direct borrow also identifies the tag of the immutable
        // value currently in that cell. Keep the snapshot separate from the
        // reference fact; a different input/local cannot use this proof.
        if let V::Expr(op, args) = &reference
            && op == "ImmRef"
            && let [V::Cell(cell)] = args.as_slice()
            && let Some(value) = self
                .cell_locals
                .get(*cell)
                .and_then(|local| self.locals.get(*local))
                .and_then(Option::as_ref)
        {
            self.variants.push((
                V::Expr("VariantValue".into(), vec![value.clone()]),
                enum_key.clone(),
                tag.clone(),
            ));
        }
        self.variants.push((reference, enum_key, tag));
    }
    fn truth(&self, value: &V) -> Option<bool> {
        if let V::Lit(v) = value {
            if v == "Bool:01" {
                return Some(true);
            }
            if v == "Bool:00" {
                return Some(false);
            }
        }
        self.conditions.iter().rev().find_map(|(v, truth)| {
            if v == value {
                Some(*truth)
            } else if *v == not(value.clone()) {
                Some(!truth)
            } else {
                None
            }
        })
    }
    fn assume(&mut self, value: V, truth: bool) {
        if let V::Expr(op, args) = &value {
            if op == "Not" {
                self.assume(args[0].clone(), !truth);
                return;
            }
        }
        if self.truth(&value).is_none() {
            self.conditions.push((value, truth));
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultKind {
    Value,
    Reference,
    MutableReference,
}
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Read,
    Write,
    Call { mutable_args: Vec<usize> },
}
#[derive(Debug)]
enum Stop {
    Op {
        key: String,
        args: Vec<V>,
        outputs: usize,
        results: Vec<ResultKind>,
        effect: Effect,
    },
    Borrow {
        local: usize,
        mutable: bool,
        ty: String,
        value: V,
    },
    Cond {
        value: V,
        yes: usize,
        no: usize,
    },
    Switch {
        value: V,
        key: String,
        arms: Vec<(String, usize)>,
    },
    End {
        key: String,
        args: Vec<V>,
    },
}
fn advance(s: &mut State, f: &Function<RcIdentifier>) -> Result<Stop, String> {
    for _ in 0..10000 {
        let pc = s.pc;
        let op = f.code().get(pc).ok_or("Control flow outside code")?;
        s.pc += 1;
        let (inputs, outputs, mutates) = match op {
            B::Nop => continue,
            B::Branch(t) => {
                s.pc = *t as usize;
                continue;
            }
            B::CopyLoc(i) => {
                s.stack.push(s.value(*i as usize)?);
                continue;
            }
            B::MoveLoc(i) => {
                s.stack.push(s.value(*i as usize)?);
                s.locals[*i as usize] = None;
                continue;
            }
            B::StLoc(i) => {
                let value = s.args(1)?.remove(0);
                if s.cell_locals.contains(&(*i as usize))
                    && s.locals[*i as usize].as_ref() != Some(&value)
                {
                    s.variants.clear();
                }
                s.locals[*i as usize] = Some(value);
                continue;
            }
            B::Pop => {
                s.args(1)?;
                continue;
            }
            B::LdConst(c) => {
                s.stack.push(literal(&c.type_, &c.data));
                continue;
            }
            B::LdTrue | B::LdFalse => {
                s.stack.push(literal(
                    Type::<RcIdentifier>::Bool,
                    &[u8::from(matches!(op, B::LdTrue))],
                ));
                continue;
            }
            B::LdU8(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U8, &n.to_le_bytes()));
                continue;
            }
            B::LdU16(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U16, &n.to_le_bytes()));
                continue;
            }
            B::LdU32(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U32, &n.to_le_bytes()));
                continue;
            }
            B::LdU64(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U64, &n.to_le_bytes()));
                continue;
            }
            B::LdU128(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U128, &n.to_le_bytes()));
                continue;
            }
            B::LdU256(n) => {
                s.stack
                    .push(literal(Type::<RcIdentifier>::U256, &n.to_le_bytes()));
                continue;
            }
            B::Pack(p) => {
                // No user constructor/destructor: retain layout and field values
                // as a typed tree. Field evaluation effects were already matched.
                // Allocation costs/VM limits are outside this model.
                let args = s.args(p.struct_.fields.0.len())?;
                s.stack.push(V::Expr(format!("{op:?}"), args));
                continue;
            }
            B::PackVariant(v) => {
                // Both VM encodings normalize to VariantRef. Its enum definition
                // includes the ordered tag table, and its instantiation identifies
                // the type arguments. pop_n_operands preserves field order.
                let fields = s.args(v.variant.fields.0.len())?;
                s.stack.push(V::Expr(format!("{op:?}"), fields));
                continue;
            }
            B::VecPack(p) if p.1 == 0 => {
                s.stack
                    .push(literal(Type::Vector(Box::new((*p.0).clone())), &[0]));
                continue;
            }
            B::VecPack(p) => {
                // Element evaluations remain ordered; constructing the typed
                // value itself has no user code. Allocation limits, like Pack,
                // are explicitly outside this diagnostic model.
                let args = s.args(p.1.try_into().map_err(|_| "Vector arity overflow")?)?;
                s.stack.push(V::Expr(format!("{op:?}"), args));
                continue;
            }
            B::Not => {
                let v = s.args(1)?.remove(0);
                s.stack.push(not(v));
                continue;
            }
            B::Eq | B::Neq | B::Lt | B::Ge | B::Gt | B::Le => {
                let mut args = s.args(2)?;
                // Structured loops can compile to a dispatch on a literal tag.
                // Evaluate equality only for concrete, same-type integer bytes.
                // A symbolic operand (including a call result) still branches.
                if matches!(op, B::Eq | B::Neq)
                    && let [V::Lit(left), V::Lit(right)] = args.as_slice()
                    && let (Some((lt, lv)), Some((rt, rv))) = (left.split_once(':'), right.split_once(':'))
                    && lt == rt && matches!(lt, "U8" | "U16" | "U32" | "U64" | "U128" | "U256")
                {
                    let equal = (lv == rv) == matches!(op, B::Eq);
                    s.stack.push(literal(Type::<RcIdentifier>::Bool, &[u8::from(equal)]));
                    continue;
                }
                let key = if matches!(op, B::Eq | B::Neq) {
                    "Eq"
                } else {
                    "Lt"
                };
                if matches!(op, B::Gt | B::Le) || (key == "Eq" && args[0] > args[1]) {
                    args.swap(0, 1);
                }
                let v = V::Expr(key.into(), args);
                s.stack.push(if matches!(op, B::Neq | B::Ge | B::Le) {
                    not(v)
                } else {
                    v
                });
                continue;
            }
            B::BrTrue(t) | B::BrFalse(t) => {
                let value = s.args(1)?.remove(0);
                let (yes, no) = if matches!(op, B::BrTrue(_)) {
                    (*t as usize, s.pc)
                } else {
                    (s.pc, *t as usize)
                };
                if let Some(truth) = s.truth(&value) {
                    s.pc = if truth { yes } else { no };
                    continue;
                }
                return Ok(Stop::Cond { value, yes, no });
            }
            B::MutBorrowLoc(i) | B::ImmBorrowLoc(i) => {
                let i = *i as usize;
                let ty = f
                    .parameters
                    .iter()
                    .chain(f.locals.iter())
                    .nth(i)
                    .ok_or("Bad local type")?;
                return Ok(Stop::Borrow {
                    local: i,
                    mutable: matches!(op, B::MutBorrowLoc(_)),
                    ty: format!("{ty:?}"),
                    value: s.value(i)?,
                });
            }
            B::FreezeRef | B::MutBorrowField(_) | B::ImmBorrowField(_) => {
                let args = s.args(1)?;
                s.stack.push(V::Expr(format!("{op:?}"), args));
                continue;
            }
            B::VariantSwitch(t) => {
                let JumpTableInner::Full(targets) = &t.jump_table;
                return Ok(Stop::Switch {
                    value: s.args(1)?.remove(0),
                    key: format!("{:?}", t.enum_),
                    arms: t
                        .enum_
                        .variants
                        .keys()
                        .zip(targets)
                        .map(|(n, t)| (n.to_string(), *t as usize))
                        .collect(),
                });
            }
            B::UnpackVariantImmRef(v) => {
                let value = s.args(1)?.remove(0);
                // Sui 1.82.3 eval.rs checks the tag, then returns field references
                // in declaration order. The tag check is redundant ONLY after
                // a switch of this exact reference to this exact enum variant.
                // Mutation/calls clear variants; field identity and aliasing are
                // retained in the symbolic tree. Gas/VM limits remain excluded.
                if s.variants.contains(&(
                    value.clone(),
                    format!("{:?}", v.enum_),
                    v.variant.name.to_string(),
                )) {
                    for index in 0..v.variant.fields.0.len() {
                        s.stack.push(V::Expr(
                            format!("{op:?}:field:{index}"),
                            vec![value.clone()],
                        ));
                    }
                    continue;
                }
                return Ok(Stop::Op {
                    key: format!("{op:?}"),
                    args: vec![value],
                    outputs: v.variant.fields.0.len(),
                    results: vec![ResultKind::Reference; v.variant.fields.0.len()],
                    effect: Effect::Read,
                });
            }
            B::Ret => {
                let args = s.args(f.return_.len())?;
                if !s.stack.is_empty() {
                    return Err("Extra return operands".into());
                }
                return Ok(Stop::End {
                    key: "Ret".into(),
                    args,
                });
            }
            B::Abort => {
                return Ok(Stop::End {
                    key: "Abort".into(),
                    args: s.args(1)?,
                });
            }
            B::Call(c) => {
                return Ok(Stop::Op {
                    key: format!("{op:?}"),
                    args: s.args(c.parameters.len())?,
                    outputs: c.return_.len(),
                    results: c
                        .return_
                        .iter()
                        .map(|t| match **t {
                            Type::Reference(true, _) => ResultKind::MutableReference,
                            Type::Reference(false, _) => ResultKind::Reference,
                            _ => ResultKind::Value,
                        })
                        .collect(),
                    effect: Effect::Call {
                        mutable_args: c
                            .parameters
                            .iter()
                            .enumerate()
                            .filter_map(|(i, t)| {
                                matches!(**t, Type::Reference(true, _)).then_some(i)
                            })
                            .collect(),
                    },
                });
            }
            B::Unpack(p) => (1, p.struct_.fields.0.len(), false),
            B::UnpackVariant(p) if p.variant.fields.0.is_empty() => {
                let args = s.args(1)?;
                if s.variants.contains(&(
                    V::Expr("VariantValue".into(), args.clone()),
                    format!("{:?}", p.enum_),
                    p.variant.name.to_string(),
                )) {
                    // The tag check succeeds and a fieldless variant yields no operands.
                    continue;
                }
                return Ok(Stop::Op {
                    key: format!("{op:?}"),
                    args,
                    outputs: 0,
                    results: vec![],
                    effect: Effect::Read,
                });
            }
            B::UnpackVariant(p) => (1, p.variant.fields.0.len(), false),
            B::UnpackVariantMutRef(p) => {
                return Ok(Stop::Op {
                    key: format!("{op:?}"),
                    args: s.args(1)?,
                    outputs: p.variant.fields.0.len(),
                    results: vec![ResultKind::Reference; p.variant.fields.0.len()],
                    effect: Effect::Read,
                });
            }
            B::ReadRef => (1, 1, false),
            B::WriteRef => (2, 0, true),
            B::Add
            | B::Sub
            | B::Mul
            | B::Div
            | B::Mod
            | B::Shl
            | B::Shr
            | B::BitOr
            | B::BitAnd
            | B::Xor
            | B::And
            | B::Or => (2, 1, false),
            B::CastU8 | B::CastU16 | B::CastU32 | B::CastU64 | B::CastU128 | B::CastU256 => {
                (1, 1, false)
            }
            B::VecLen(_) => (1, 1, false),
            B::VecImmBorrow(_) | B::VecMutBorrow(_) => (2, 1, false),
            B::VecPushBack(_) => (2, 0, true),
            B::VecPopBack(_) => (1, 1, true),
            B::VecUnpack(p) => (
                1,
                p.1.try_into().map_err(|_| "Vector arity overflow")?,
                false,
            ),
            B::VecSwap(_) => (3, 0, true),
            _ => return Err(format!("Unsupported instruction at {pc}: {op:?}")),
        };
        return Ok(Stop::Op {
            key: format!("{op:?}"),
            args: s.args(inputs)?,
            outputs,
            results: vec![
                if matches!(op, B::VecImmBorrow(_) | B::VecMutBorrow(_)) {
                    ResultKind::Reference
                } else {
                    ResultKind::Value
                };
                outputs
            ],
            effect: if mutates { Effect::Write } else { Effect::Read },
        });
    }
    Err("Administrative instruction budget exceeded".into())
}
// State key alpha-renames *jointly*, retaining every cross-program correlation.
// No branch is sampled/unrolled a fixed number of times and declared equivalent.
fn state_key(a: &State, b: &State, symbols: &mut BTreeMap<String, usize>) -> String {
    fn val(v: &V, ids: &mut BTreeMap<u32, usize>, symbols: &mut BTreeMap<String, usize>) -> String {
        match v {
            V::Atom(i, deps) => {
                let next = ids.len();
                let n = *ids.entry(*i).or_insert(next);
                format!("a{n}:{deps:?}")
            }
            V::Lit(s) => format!("l{s:?}"),
            V::Cell(i) => format!("c{i}"),
            V::Expr(op, args) => {
                // Intern complete type/operator descriptions without losing
                // identity. Large struct layouts otherwise repeat in every key.
                let symbol = if let Some(id) = symbols.get(op) {
                    *id
                } else {
                    let id = symbols.len();
                    symbols.insert(op.clone(), id);
                    id
                };
                format!(
                    "e{symbol}{:?}",
                    args.iter()
                        .map(|v| val(v, ids, symbols))
                        .collect::<Vec<_>>()
                )
            }
        }
    }
    let mut ids = BTreeMap::new();
    let mut parts = vec![];
    for s in [a, b] {
        parts.push(format!("{}:{:?}", s.pc, s.cell_locals));
        for l in &s.locals {
            parts.push(
                l.as_ref()
                    .map(|v| val(v, &mut ids, symbols))
                    .unwrap_or("none".into()),
            )
        }
        parts.push(format!(
            "stack:{:?}",
            s.stack
                .iter()
                .map(|v| val(v, &mut ids, symbols))
                .collect::<Vec<_>>()
        ));
        for (v, e, n) in &s.variants {
            parts.push(format!("{}:{e}:{n}", val(v, &mut ids, symbols)))
        }
        for (v, truth) in &s.conditions {
            parts.push(format!("condition:{}:{truth}", val(v, &mut ids, symbols)));
        }
    }
    format!("{parts:?}")
}

// Widen only live boolean locals at busy pairs of program points. Retaining
// every combination of saved flags can make a long loop exponential. Use
// one fresh unknown per DISTINCT value across both machines: agreeing flags
// remain paired, differing flags never become equal. Their old truth facts
// no longer apply, so subsequent tests explore both outcomes. This can add
// paths but never discards one. Keep any reference dependencies intact.
fn widen_booleans(
    x: &mut State,
    y: &mut State,
    a: &Function<RcIdentifier>,
    b: &Function<RcIdentifier>,
    fresh: &mut u32,
) {
    let mut ids = BTreeMap::new();
    for (state, f) in [(x, a), (y, b)] {
        let types = f.parameters.iter().chain(f.locals.iter());
        for (slot, ty) in state.locals.iter_mut().zip(types) {
            let Some(v) = slot else { continue };
            if !matches!(**ty, Type::Bool) {
                continue;
            }
            let mut reachable = BTreeSet::new();
            cells(v, &mut reachable);
            if !reachable.is_empty() {
                continue;
            }
            let id = ids.entry(v.clone()).or_insert_with(|| {
                let id = *fresh;
                *fresh += 1;
                id
            });
            *v = V::Atom(*id, vec![]);
        }
    }
}

// Dead compiler temporaries must not keep every loop iteration distinct. A
// backward may-read analysis is conservative across all CFG successors; locals
// reachable through a live reference are retained separately below.
fn live_locals(f: &Function<RcIdentifier>) -> Vec<BTreeSet<usize>> {
    let code = f.code();
    let mut live = vec![BTreeSet::new(); code.len()];
    loop {
        let mut changed = false;
        for (pc, op) in code.iter().enumerate().rev() {
            let successors = match op {
                B::Ret | B::Abort => vec![],
                B::Branch(t) => vec![*t as usize],
                B::BrTrue(t) | B::BrFalse(t) => vec![pc + 1, *t as usize],
                B::VariantSwitch(t) => {
                    let JumpTableInner::Full(ts) = &t.jump_table;
                    ts.iter().map(|t| *t as usize).collect()
                }
                _ => vec![pc + 1],
            };
            let mut next = BTreeSet::new();
            for successor in successors {
                if let Some(set) = live.get(successor) {
                    next.extend(set);
                }
            }
            match op {
                B::StLoc(i) => {
                    next.remove(&(*i as usize));
                }
                B::CopyLoc(i) | B::MoveLoc(i) | B::ImmBorrowLoc(i) | B::MutBorrowLoc(i) => {
                    next.insert(*i as usize);
                }
                _ => (),
            }
            if live[pc] != next {
                live[pc] = next;
                changed = true;
            }
        }
        if !changed {
            return live;
        }
    }
}
fn discard_dead_locals(s: &mut State, live: &[BTreeSet<usize>]) {
    let Some(mut keep) = live.get(s.pc).cloned() else {
        return;
    };
    let mut reachable = BTreeSet::new();
    for v in &s.stack {
        cells(v, &mut reachable);
    }
    for (v, _, _) in &s.variants {
        cells(v, &mut reachable);
    }
    loop {
        let before = (keep.len(), reachable.len());
        for i in &keep {
            if let Some(Some(v)) = s.locals.get(*i) {
                cells(v, &mut reachable);
            }
        }
        for c in &reachable {
            if let Some(i) = s.cell_locals.get(*c) {
                keep.insert(*i);
            }
        }
        if before == (keep.len(), reachable.len()) {
            break;
        }
    }
    for (i, v) in s.locals.iter_mut().enumerate() {
        if !keep.contains(&i) {
            *v = None;
        }
    }
    fn contains(value: &V, fact: &V) -> bool {
        value == fact
            || match value {
                V::Expr(_, args) => args.iter().any(|v| contains(v, fact)),
                _ => false,
            }
    }
    // Keep facts only for saved predicate values. Forgetting a fact is a safe
    // over-approximation; retaining an entire branch history across loops would
    // create exponential states for comparisons that are never reused.
    s.conditions.retain(|(v, _)| {
        s.locals
            .iter()
            .flatten()
            .chain(&s.stack)
            .any(|value| contains(value, v))
    });
}
// A borrow whose last reference is gone cannot constrain aliasing at a later
// borrow. Collect both states together, retaining every cell reachable from a
// value or a saved fact; live locals already include indirect cell contents.
fn collect_dead_cells(x: &mut State, y: &mut State) {
    if x.cell_locals.is_empty() {
        return;
    }
    let mut live = BTreeSet::new();
    for s in [&*x, &*y] {
        for v in s.locals.iter().flatten()
            .chain(&s.stack)
            .chain(s.variants.iter().map(|fact| &fact.0))
            .chain(s.conditions.iter().map(|fact| &fact.0))
        {
            cells(v, &mut live);
        }
    }
    if live.len() == x.cell_locals.len() {
        return;
    }
    let mut ids = vec![None; x.cell_locals.len()];
    for (new, &old) in live.iter().enumerate() {
        ids[old] = Some(new);
    }
    fn rename(value: &mut V, ids: &[Option<usize>]) {
        match value {
            V::Cell(id) => *id = ids[*id].unwrap(),
            V::Atom(_, deps) => deps.iter_mut().for_each(|id| *id = ids[*id].unwrap()),
            V::Expr(_, args) => args.iter_mut().for_each(|v| rename(v, ids)),
            V::Lit(_) => (),
        }
    }
    for s in [x, y] {
        s.cell_locals = live.iter().map(|&id| s.cell_locals[id]).collect();
        for v in s.locals.iter_mut().flatten()
            .chain(&mut s.stack)
            .chain(s.variants.iter_mut().map(|fact| &mut fact.0))
            .chain(s.conditions.iter_mut().map(|fact| &mut fact.0))
        {
            rename(v, &ids);
        }
    }
}

fn matching_memory<'a>(
    x: &State,
    y: &State,
    values: impl IntoIterator<Item = &'a V>,
) -> Result<BTreeSet<usize>, String> {
    let mut pending = BTreeSet::new();
    for value in values {
        cells(value, &mut pending)
    }
    let mut checked = BTreeSet::new();
    while let Some(c) = pending.pop_first() {
        if !checked.insert(c) {
            continue;
        }
        let a = x
            .cell_locals
            .get(c)
            .and_then(|i| x.locals.get(*i))
            .ok_or("Unknown original reference cell")?;
        let b = y
            .cell_locals
            .get(c)
            .and_then(|i| y.locals.get(*i))
            .ok_or("Unknown rebuilt reference cell")?;
        if a != b {
            return Err("Referenced local contents differ".into());
        }
        if let Some(value) = a {
            cells(value, &mut pending)
        }
    }
    Ok(checked)
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyComparison {
    pub status: &'static str,
    pub paired_states: usize,
    pub reason: String,
}

/// Upstream normalized equivalence assumes that dependencies already agree on
/// each callee signature. Here linkage is unverified, so check it explicitly.
pub fn normalized_identical(a: &Function<RcIdentifier>, b: &Function<RcIdentifier>) -> bool {
    a.equivalent(b)
        && a.code().iter().zip(b.code()).all(|(x, y)| match (x, y) {
            (B::Call(f), B::Call(g)) => f.parameters == g.parameters && f.return_ == g.return_,
            _ => true,
        })
}

/// Both enclosing modules MUST have passed the Move bytecode verifier and their
/// layouts/ACLs must be compared separately. A match is a restricted diagnostic,
/// not permission to bypass the production coverage gate.
pub fn compare(a: &Function<RcIdentifier>, b: &Function<RcIdentifier>) -> BodyComparison {
    let mut count = 0;
    let result = (|| -> Result<(), String> {
        if a.parameters != b.parameters
            || a.return_ != b.return_
            || a.type_parameters != b.type_parameters
            || a.visibility != b.visibility
            || a.is_entry != b.is_entry
        {
            return Err("Function interface differs".into());
        }
        if a.code().is_empty() || b.code().is_empty() {
            return Err("Native/empty body needs separate verification".into());
        }
        let mut queue = vec![(State::new(a), State::new(b))];
        let (live_a, live_b) = (live_locals(a), live_locals(b));
        let mut seen = HashSet::new();
        let mut symbols = BTreeMap::new();
        let mut fresh = a.parameters.len() as u32;
        let mut locations = BTreeMap::<(usize, usize), usize>::new();
        while let Some((mut x, mut y)) = queue.pop() {
            const PRECISE_STATES_PER_PAIR: usize = 64;
            if locations.get(&(x.pc, y.pc)).copied().unwrap_or(0) >= PRECISE_STATES_PER_PAIR {
                widen_booleans(&mut x, &mut y, a, b, &mut fresh);
            }
            discard_dead_locals(&mut x, &live_a);
            discard_dead_locals(&mut y, &live_b);
            collect_dead_cells(&mut x, &mut y);
            if !seen.insert(state_key(&x, &y, &mut symbols)) {
                continue;
            }
            count += 1;
            *locations.entry((x.pc, y.pc)).or_default() += 1;
            if count > 200_000 {
                let mut busiest: Vec<_> = locations.into_iter().collect();
                busiest.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
                busiest.truncate(5);
                return Err(format!(
                    "Paired-state budget exceeded; busiest offsets: {busiest:?}"
                ));
            }
            let before = (x.pc, y.pc);
            let (x_before, y_before) = (x.clone(), y.clone());
            let sx = advance(&mut x, a)?;
            let sy = advance(&mut y, b)?;
            match (sx, sy) {
                (Stop::End { key: k, args: xs }, Stop::End { key: l, args: ys })
                    if k == l && xs == ys =>
                {
                    matching_memory(&x, &y, &xs)?;
                }
                (
                    Stop::Cond {
                        value: v,
                        yes: t,
                        no: f,
                    },
                    Stop::Cond {
                        value: w,
                        yes: u,
                        no: g,
                    },
                ) => {
                    let (u, g) = if v == w {
                        (u, g)
                    } else if v == not(w.clone()) {
                        (g, u)
                    } else {
                        return Err(format!("Condition operands differ near {before:?}"));
                    };
                    let (mut xt, mut yt) = (x.clone(), y.clone());
                    xt.pc = t;
                    yt.pc = u;
                    xt.assume(v.clone(), true);
                    yt.assume(v.clone(), true);
                    queue.push((xt, yt));
                    x.pc = f;
                    y.pc = g;
                    x.assume(v.clone(), false);
                    y.assume(v, false);
                    queue.push((x, y));
                }
                (
                    Stop::Switch {
                        value: v,
                        key: k,
                        arms: xs,
                    },
                    Stop::Switch {
                        value: w,
                        key: l,
                        arms: ys,
                    },
                ) if v == w && k == l && xs.len() == ys.len() => {
                    for ((n, t), (m, u)) in xs.into_iter().zip(ys) {
                        if n != m {
                            return Err("Variant tag order changed".into());
                        }
                        let (mut xt, mut yt) = (x.clone(), y.clone());
                        xt.pc = t;
                        yt.pc = u;
                        xt.record_variant(v.clone(), k.clone(), n);
                        yt.record_variant(w.clone(), l.clone(), m);
                        queue.push((xt, yt));
                    }
                }
                (
                    Stop::Borrow {
                        local: i,
                        mutable: m,
                        ty: t,
                        value: v,
                    },
                    Stop::Borrow {
                        local: j,
                        mutable: n,
                        ty: u,
                        value: w,
                    },
                ) if m == n && t == u && v == w => {
                    let ci = x.cell_locals.iter().position(|p| *p == i);
                    let cj = y.cell_locals.iter().position(|p| *p == j);
                    let cell = match (ci, cj) {
                        (Some(p), Some(q)) if p == q => p,
                        (None, None) => {
                            let c = x.cell_locals.len();
                            x.cell_locals.push(i);
                            y.cell_locals.push(j);
                            c
                        }
                        _ => return Err(format!("Local reference alias differs near {before:?}")),
                    };
                    let v = V::Expr(
                        if m { "MutRef" } else { "ImmRef" }.into(),
                        vec![V::Cell(cell)],
                    );
                    x.stack.push(v.clone());
                    y.stack.push(v);
                    queue.push((x, y));
                }
                (
                    Stop::Op {
                        key: k,
                        args: xs,
                        outputs: n,
                        results: r,
                        effect: m,
                    },
                    Stop::Op {
                        key: l,
                        args: ys,
                        outputs: o,
                        results: s,
                        effect: p,
                    },
                ) if k == l && xs == ys && n == o && r == s && m == p => {
                    // Validate contents before abstracting a callee's effect. Never
                    // erase different local state behind an otherwise equal ref.
                    let deps =
                        matching_memory(&x, &y, &xs).map_err(|e| format!("{e} near {before:?}"))?;
                    // Move reference_safety::AbstractState::call allows a
                    // returned &mut to descend only from &mut arguments.
                    // Read-only inputs still participate in the check above.
                    let writable = match &m {
                        Effect::Call { mutable_args } => {
                            matching_memory(&x, &y, mutable_args.iter().map(|&i| &xs[i]))?
                        }
                        Effect::Write => deps.clone(),
                        Effect::Read => BTreeSet::new(),
                    };
                    if m != Effect::Read {
                        for c in &writable {
                            let v = V::Atom(fresh, vec![]);
                            fresh += 1;
                            x.locals[x.cell_locals[*c]] = Some(v.clone());
                            y.locals[y.cell_locals[*c]] = Some(v);
                        }
                        x.variants.clear();
                        y.variants.clear();
                    }
                    for kind in r {
                        let v = V::Atom(
                            fresh,
                            match kind {
                                ResultKind::Value => vec![],
                                ResultKind::Reference => deps.iter().copied().collect(),
                                ResultKind::MutableReference => writable.iter().copied().collect(),
                            },
                        );
                        fresh += 1;
                        x.stack.push(v.clone());
                        y.stack.push(v);
                    }
                    queue.push((x, y));
                }
                // Control layout can differ even when every effect is in the
                // same order on every path. Split the conditional side and
                // retain the other side BEFORE its next operation; no read,
                // call, abort or write is silently skipped or reordered.
                (Stop::Cond { value, yes, no }, _) => {
                    for (target, truth) in [(yes, true), (no, false)] {
                        let (mut xt, mut yt) = (x.clone(), y_before.clone());
                        xt.pc = target;
                        xt.assume(value.clone(), truth);
                        yt.assume(value.clone(), truth);
                        queue.push((xt, yt));
                    }
                }
                (_, Stop::Cond { value, yes, no }) => {
                    for (target, truth) in [(yes, true), (no, false)] {
                        let (mut xt, mut yt) = (x_before.clone(), y.clone());
                        yt.pc = target;
                        xt.assume(value.clone(), truth);
                        yt.assume(value.clone(), truth);
                        queue.push((xt, yt));
                    }
                }
                (sx, sy) => {
                    return Err(format!(
                        "Unmatched operation near {before:?}: {sx:?} versus {sy:?}"
                    ));
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(())=>BodyComparison{status:"matched-under-model",paired_states:count,reason:"All paired paths matched under conservative instruction model v2; excludes gas, resource limits and dependency implementations".into()},
        Err(reason)=>BodyComparison{status:"unverified",paired_states:count,reason},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use move_binary_format::{
        file_format::{self as ff, Bytecode as I, SignatureToken as T},
        normalized::{Module, RcPool},
    };

    fn module(params: Vec<T>, returns: Vec<T>, locals: Vec<T>, code: Vec<I>) -> ff::CompiledModule {
        let mut m = ff::basic_test_module();
        let mut indices = vec![];
        for types in [params, returns, locals] {
            let sig = ff::Signature(types);
            let i = if let Some(i) = m.signatures.iter().position(|s| s == &sig) {
                i
            } else {
                m.signatures.push(sig);
                m.signatures.len() - 1
            };
            indices.push(ff::SignatureIndex(i as u16));
        }
        m.function_handles[0].parameters = indices[0];
        m.function_handles[0].return_ = indices[1];
        let body = m.function_defs[0].code.as_mut().unwrap();
        body.locals = indices[2];
        body.code = code;
        move_bytecode_verifier::verify_module_unmetered(&m)
            .expect("Test must use valid Move bytecode");
        m
    }
    fn check(a: ff::CompiledModule, b: ff::CompiledModule, matched: bool) {
        let mut pool = RcPool::new();
        let a = Module::new(&mut pool, &a, true);
        let b = Module::new(&mut pool, &b, true);
        let result = compare(
            a.functions.values().next().unwrap(),
            b.functions.values().next().unwrap(),
        );
        assert_eq!(
            result.status == "matched-under-model",
            matched,
            "{result:?}"
        );
    }

    #[test]
    fn literal_dispatch_checks_the_reachable_result_and_keeps_symbolic_conditions() {
        let direct = module(vec![T::U64], vec![T::U64], vec![], vec![I::LdU64(11), I::Ret]);
        let dispatch = |tag| module(vec![T::U64], vec![T::U64], vec![], vec![
            tag, I::LdU64(4), I::Eq, I::BrFalse(6),
            I::LdU64(11), I::Ret, I::LdU64(22), I::Ret,
        ]);
        check(direct.clone(), dispatch(I::LdU64(4)), true);
        check(direct.clone(), dispatch(I::LdU64(5)), false);
        check(direct, dispatch(I::CopyLoc(0)), false);
    }

    fn enum_with_pair_variant() -> ff::CompiledModule {
        let mut m = ff::basic_test_module_with_enum();
        let mut ident = |name: &str| {
            let i = ff::IdentifierIndex(m.identifiers.len() as u16);
            m.identifiers.push(name.parse().unwrap());
            i
        };
        let some = ident("Some");
        let first = ident("first");
        let second = ident("second");
        m.enum_defs[0].variants.push(ff::VariantDefinition {
            variant_name: some,
            fields: vec![
                ff::FieldDefinition {
                    name: first,
                    signature: ff::TypeSignature(T::U64),
                },
                ff::FieldDefinition {
                    name: second,
                    signature: ff::TypeSignature(T::U64),
                },
            ],
        });
        m.variant_handles.push(ff::VariantHandle {
            enum_def: ff::EnumDefinitionIndex(0),
            variant: 1,
        });
        m
    }

    fn enum_reference_module(
        redundant_unpack: bool,
        second_field: bool,
        swap_tags: bool,
    ) -> ff::CompiledModule {
        let mut m = enum_with_pair_variant();
        let parameter = ff::SignatureIndex(m.signatures.len() as u16);
        m.signatures
            .push(ff::Signature(vec![T::Reference(Box::new(T::Datatype(
                ff::DatatypeHandleIndex(1),
            )))]));
        let returns = ff::SignatureIndex(m.signatures.len() as u16);
        m.signatures.push(ff::Signature(vec![T::U64]));
        let locals = ff::SignatureIndex(m.signatures.len() as u16);
        m.signatures
            .push(ff::Signature(vec![T::Reference(Box::new(T::U64))]));
        m.function_handles[0].parameters = parameter;
        m.function_handles[0].return_ = returns;
        let body = m.function_defs[0].code.as_mut().unwrap();
        body.locals = locals;
        body.code = vec![
            I::CopyLoc(0),
            I::VariantSwitch(ff::VariantJumpTableIndex(0)),
            I::MoveLoc(0),
            I::UnpackVariantImmRef(ff::VariantHandleIndex(0)),
            I::LdU64(0),
            I::Ret,
        ];
        if redundant_unpack {
            body.code.extend([
                I::CopyLoc(0),
                I::UnpackVariantImmRef(ff::VariantHandleIndex(1)),
                I::Pop,
                I::Pop,
            ]);
        }
        body.code.extend([
            I::MoveLoc(0),
            I::UnpackVariantImmRef(ff::VariantHandleIndex(1)),
        ]);
        if second_field {
            body.code.extend([I::StLoc(1), I::Pop, I::MoveLoc(1)]);
        } else {
            body.code.push(I::Pop);
        }
        body.code.extend([I::ReadRef, I::Ret]);
        body.jump_tables = vec![ff::VariantJumpTable {
            head_enum: ff::EnumDefinitionIndex(0),
            jump_table: ff::JumpTableInner::Full(if swap_tags { vec![6, 2] } else { vec![2, 6] }),
        }];
        move_bytecode_verifier::verify_module_unmetered(&m).expect("valid enum test bytecode");
        m
    }
    #[test]
    fn tagged_enum_reference_unpacks_preserve_field_identity() {
        check(
            enum_reference_module(true, false, false),
            enum_reference_module(false, false, false),
            true,
        );
        check(
            enum_reference_module(true, false, false),
            enum_reference_module(false, true, false),
            false,
        );
        check(
            enum_reference_module(true, false, false),
            enum_reference_module(false, false, true),
            false,
        );
    }

    #[test]
    fn decompilation_never_redirects_an_unpack_to_the_switch_subject() {
        // The switch reads l1, but the tag check and field read are on l0.
        // Matching variant names do not prove that both inputs have the same tag.
        let mut m = enum_reference_module(false, false, false);
        let params = &mut m.signatures[m.function_handles[0].parameters.0 as usize].0;
        params.push(params[0].clone());
        m.function_defs[0].code.as_mut().unwrap().code[0] = I::MoveLoc(1);
        move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
        let mut bytes = vec![];
        m.serialize_with_version(m.version, &mut bytes).unwrap();
        let result = crate::decompile_verified_bytecode(&bytes);
        assert!(matches!(&result, Err(e) if e.contains("unpack")), "{result:?}");
    }

    #[test]
    fn fieldless_unpack_requires_the_switched_value_and_tag() {
        let make = |unpack: Option<(u8, u16)>| {
            let mut m = enum_with_pair_variant();
            m.enum_defs[0].variants[1].fields.clear();
            m.datatype_handles[1].abilities = ff::AbilitySet::PRIMITIVES;
            let enum_ty = T::Datatype(ff::DatatypeHandleIndex(1));
            m.function_handles[0].parameters = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![enum_ty.clone(), enum_ty]));
            m.function_handles[0].return_ = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![T::U64]));
            let body = m.function_defs[0].code.as_mut().unwrap();
            body.code = vec![I::ImmBorrowLoc(0), I::VariantSwitch(ff::VariantJumpTableIndex(0))];
            if let Some((local, tag)) = unpack {
                body.code.extend([I::MoveLoc(local), I::UnpackVariant(ff::VariantHandleIndex(tag))]);
            }
            body.code.extend([I::LdU64(42), I::Ret]);
            let second = body.code.len() as u16;
            body.code.extend([I::LdU64(7), I::Ret]);
            body.jump_tables = vec![ff::VariantJumpTable {
                head_enum: ff::EnumDefinitionIndex(0),
                jump_table: ff::JumpTableInner::Full(vec![2, second]),
            }];
            move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
            m
        };
        check(make(None), make(Some((0, 0))), true);
        check(make(None), make(Some((0, 1))), false);
        check(make(None), make(Some((1, 0))), false);
    }

    #[test]
    fn collecting_expired_borrows_preserves_live_aliases_on_both_sides() {
        let mut x = State {
            pc: 0,
            locals: vec![Some(V::Atom(0, vec![])), Some(V::Atom(1, vec![])), None],
            stack: vec![V::Expr("ImmRef".into(), vec![V::Cell(2)])],
            cell_locals: vec![2, 0, 1],
            variants: vec![],
            conditions: vec![],
        };
        let mut y = x.clone();
        // A call result may alias the first local in either program. Here just
        // the rebuilt stack still has it. The joint correspondence must survive.
        y.stack.push(V::Atom(3, vec![1]));
        collect_dead_cells(&mut x, &mut y);
        assert_eq!(x.cell_locals, vec![0, 1]);
        assert_eq!(y.cell_locals, x.cell_locals);
        assert_eq!(x.stack[0], V::Expr("ImmRef".into(), vec![V::Cell(1)]));
        assert_eq!(y.stack, vec![x.stack[0].clone(), V::Atom(3, vec![0])]);
        assert!(matching_memory(&x, &y, &y.stack).is_ok());
        y.locals.swap(0, 1);
        assert!(matching_memory(&x, &y, &y.stack).is_err());
    }

    #[test]
    fn pack_variant_preserves_tag_and_field_values_in_order() {
        let constructor = |code| {
            let mut m = enum_with_pair_variant();
            m.function_handles[0].return_ = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures
                .push(ff::Signature(vec![T::Datatype(ff::DatatypeHandleIndex(1))]));
            m.function_defs[0].code.as_mut().unwrap().code = code;
            move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
            m
        };
        let empty = I::PackVariant(ff::VariantHandleIndex(0));
        let pair = I::PackVariant(ff::VariantHandleIndex(1));
        let unit = constructor(vec![empty.clone(), I::Ret]);
        check(unit.clone(), constructor(vec![I::Nop, empty, I::Ret]), true);
        let values = |a, b| constructor(vec![I::LdU64(a), I::LdU64(b), pair.clone(), I::Ret]);
        check(values(1, 2), values(1, 2), true);
        check(values(1, 2), values(2, 1), false);
        check(unit.clone(), values(1, 2), false);

        // Two empty variants in the same enum differ only by the tag selected.
        let mut left = unit;
        left.enum_defs[0].variants[1].fields.clear();
        let mut right = left.clone();
        right.function_defs[0].code.as_mut().unwrap().code[0] = pair.clone();
        move_bytecode_verifier::verify_module_unmetered(&left).unwrap();
        move_bytecode_verifier::verify_module_unmetered(&right).unwrap();
        check(left, right, false);

        // The name and fields are identical, but the serialized tag changes.
        let mut reordered = values(1, 2);
        reordered.enum_defs[0].variants.swap(0, 1);
        reordered.variant_handles[0].variant = 1;
        reordered.variant_handles[1].variant = 0;
        move_bytecode_verifier::verify_module_unmetered(&reordered).unwrap();
        check(values(1, 2), reordered, false);
    }

    #[test]
    fn pack_variant_generic_retains_even_phantom_type_arguments() {
        let compare_markers = |type_arg| {
            let mut m = ff::basic_test_module_with_enum();
            m.datatype_handles[1].abilities = ff::AbilitySet::PRIMITIVES;
            m.datatype_handles[1]
                .type_parameters
                .push(ff::DatatypeTyParameter {
                    constraints: ff::AbilitySet::EMPTY,
                    is_phantom: true,
                });
            m.function_handles[0].return_ = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![T::Bool]));
            let type_parameters = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![type_arg]));
            m.enum_def_instantiations.push(ff::EnumDefInstantiation {
                def: ff::EnumDefinitionIndex(0),
                type_parameters,
            });
            m.variant_instantiation_handles
                .push(ff::VariantInstantiationHandle {
                    enum_def: ff::EnumDefInstantiationIndex(0),
                    variant: 0,
                });
            let pack = I::PackVariantGeneric(ff::VariantInstantiationHandleIndex(0));
            m.function_defs[0].code.as_mut().unwrap().code =
                vec![pack.clone(), pack, I::Eq, I::Ret];
            move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
            m
        };
        check(compare_markers(T::U8), compare_markers(T::U8), true);
        check(compare_markers(T::U8), compare_markers(T::U64), false);
    }

    #[test]
    fn split_control_layout_still_matches_every_observable_operation() {
        let p = vec![T::Reference(Box::new(T::U64)), T::Bool];
        let original = module(
            p.clone(),
            vec![T::U64],
            vec![],
            vec![
                I::CopyLoc(1),
                I::BrFalse(5),
                I::MoveLoc(0),
                I::ReadRef,
                I::Ret,
                I::MoveLoc(0),
                I::ReadRef,
                I::Ret,
            ],
        );
        let hoisted = module(
            p.clone(),
            vec![T::U64],
            vec![T::U64],
            vec![
                I::MoveLoc(0),
                I::ReadRef,
                I::StLoc(2),
                I::MoveLoc(1),
                I::BrFalse(7),
                I::MoveLoc(2),
                I::Ret,
                I::MoveLoc(2),
                I::Ret,
            ],
        );
        check(original, hoisted.clone(), true);
        let conditional_abort = module(
            p,
            vec![T::U64],
            vec![],
            vec![
                I::CopyLoc(1),
                I::BrFalse(5),
                I::MoveLoc(0),
                I::ReadRef,
                I::Ret,
                I::LdU64(7),
                I::Abort,
            ],
        );
        check(conditional_abort, hoisted, false);
    }
    #[test]
    fn harmless_local_shuffle_and_discard() {
        check(
            module(
                vec![T::U64],
                vec![T::U64],
                vec![T::U64],
                vec![
                    I::CopyLoc(0),
                    I::StLoc(1),
                    I::MoveLoc(0),
                    I::Pop,
                    I::MoveLoc(1),
                    I::Ret,
                ],
            ),
            module(
                vec![T::U64],
                vec![T::U64],
                vec![],
                vec![I::MoveLoc(0), I::Ret],
            ),
            true,
        );
    }
    #[test]
    fn reversed_comparison_is_total_but_boundary_changes_are_rejected() {
        let a = module(
            vec![T::U64, T::U64],
            vec![T::Bool],
            vec![],
            vec![I::MoveLoc(0), I::MoveLoc(1), I::Ge, I::Ret],
        );
        check(
            a.clone(),
            module(
                vec![T::U64, T::U64],
                vec![T::Bool],
                vec![],
                vec![I::MoveLoc(1), I::MoveLoc(0), I::Le, I::Ret],
            ),
            true,
        );
        check(
            a,
            module(
                vec![T::U64, T::U64],
                vec![T::Bool],
                vec![],
                vec![I::MoveLoc(1), I::MoveLoc(0), I::Lt, I::Ret],
            ),
            false,
        );
    }
    #[test]
    fn busy_joins_still_reject_different_flags_and_late_effects() {
        // The first 128 combinations take the false branch for parameter 0.
        // Keep all flags live at the join to exercise boolean widening.
        let make = |first: I, code: u64| {
            let mut ops = vec![];
            for i in 0..8 {
                let start = ops.len() as u16;
                ops.extend([
                    I::MoveLoc(i),
                    I::BrFalse(start + 5),
                    if i == 0 { first.clone() } else { I::LdTrue },
                    I::StLoc(i + 8),
                    I::Branch(start + 7),
                    I::LdFalse,
                    I::StLoc(i + 8),
                ]);
            }
            for i in 9..16 {
                ops.extend([I::MoveLoc(i), I::Pop]);
            }
            let end = ops.len() as u16;
            ops.extend([
                I::MoveLoc(8),
                I::BrFalse(end + 4),
                I::LdU64(code),
                I::Abort,
                I::Ret,
            ]);
            module(vec![T::Bool; 8], vec![], vec![T::Bool; 8], ops)
        };
        let original = make(I::LdTrue, 17);
        check(original.clone(), original.clone(), true);
        check(original.clone(), make(I::LdFalse, 17), false);
        check(original, make(I::LdTrue, 18), false);
    }

    #[test]
    fn repeated_condition_uses_path_fact_but_reassignment_invalidates_it() {
        let a = module(
            vec![T::Bool],
            vec![T::U64],
            vec![],
            vec![
                I::MoveLoc(0),
                I::BrFalse(4),
                I::LdU64(7),
                I::Ret,
                I::LdU64(9),
                I::Ret,
            ],
        );
        let b = module(
            vec![T::Bool],
            vec![T::U64],
            vec![],
            vec![
                I::CopyLoc(0),
                I::BrFalse(8),
                I::MoveLoc(0),
                I::BrFalse(6),
                I::LdU64(7),
                I::Ret,
                I::LdU64(100),
                I::Ret,
                I::LdU64(9),
                I::Ret,
            ],
        );
        check(a.clone(), b, true);
        let c = module(
            vec![T::Bool],
            vec![T::U64],
            vec![],
            vec![
                I::CopyLoc(0),
                I::BrFalse(10),
                I::LdFalse,
                I::StLoc(0),
                I::MoveLoc(0),
                I::BrFalse(8),
                I::LdU64(7),
                I::Ret,
                I::LdU64(100),
                I::Ret,
                I::LdU64(9),
                I::Ret,
            ],
        );
        check(a, c, false);
    }
    #[test]
    fn changed_arithmetic_or_operand_order_is_not_a_compiler_difference() {
        let a = module(
            vec![T::U64, T::U64],
            vec![T::U64],
            vec![],
            vec![I::MoveLoc(0), I::MoveLoc(1), I::Div, I::Ret],
        );
        check(
            a.clone(),
            module(
                vec![T::U64, T::U64],
                vec![T::U64],
                vec![],
                vec![I::MoveLoc(1), I::MoveLoc(0), I::Div, I::Ret],
            ),
            false,
        );
        check(
            a,
            module(
                vec![T::U64, T::U64],
                vec![T::U64],
                vec![],
                vec![I::MoveLoc(0), I::MoveLoc(1), I::Mul, I::Ret],
            ),
            false,
        );
    }
    #[test]
    fn branch_complement_must_preserve_abort_path_and_code() {
        let a = module(
            vec![T::Bool],
            vec![T::U64],
            vec![],
            vec![
                I::MoveLoc(0),
                I::BrFalse(4),
                I::LdU64(8),
                I::Ret,
                I::LdU64(3),
                I::Abort,
            ],
        );
        let b = module(
            vec![T::Bool],
            vec![T::U64],
            vec![],
            vec![
                I::MoveLoc(0),
                I::Not,
                I::BrTrue(5),
                I::LdU64(8),
                I::Ret,
                I::LdU64(3),
                I::Abort,
            ],
        );
        check(a.clone(), b, true);
        check(
            a.clone(),
            module(
                vec![T::Bool],
                vec![T::U64],
                vec![],
                vec![
                    I::MoveLoc(0),
                    I::BrTrue(4),
                    I::LdU64(8),
                    I::Ret,
                    I::LdU64(3),
                    I::Abort,
                ],
            ),
            false,
        );
        check(
            a,
            module(
                vec![T::Bool],
                vec![T::U64],
                vec![],
                vec![
                    I::MoveLoc(0),
                    I::BrFalse(4),
                    I::LdU64(8),
                    I::Ret,
                    I::LdU64(4),
                    I::Abort,
                ],
            ),
            false,
        );
    }
    #[test]
    fn write_value_and_reference_target_are_checked() {
        let params = vec![
            T::MutableReference(Box::new(T::U64)),
            T::MutableReference(Box::new(T::U64)),
        ];
        let a = module(
            params.clone(),
            vec![],
            vec![],
            vec![
                I::LdU64(1),
                I::MoveLoc(0),
                I::WriteRef,
                I::MoveLoc(1),
                I::Pop,
                I::Ret,
            ],
        );
        check(
            a.clone(),
            module(
                params.clone(),
                vec![],
                vec![],
                vec![
                    I::LdU64(2),
                    I::MoveLoc(0),
                    I::WriteRef,
                    I::MoveLoc(1),
                    I::Pop,
                    I::Ret,
                ],
            ),
            false,
        );
        check(
            a,
            module(
                params,
                vec![],
                vec![],
                vec![
                    I::LdU64(1),
                    I::MoveLoc(1),
                    I::WriteRef,
                    I::MoveLoc(0),
                    I::Pop,
                    I::Ret,
                ],
            ),
            false,
        );
    }
    #[test]
    fn return_tuple_order_matters() {
        check(
            module(
                vec![T::U64, T::U64],
                vec![T::U64, T::U64],
                vec![],
                vec![I::MoveLoc(0), I::MoveLoc(1), I::Ret],
            ),
            module(
                vec![T::U64, T::U64],
                vec![T::U64, T::U64],
                vec![],
                vec![I::MoveLoc(1), I::MoveLoc(0), I::Ret],
            ),
            false,
        );
    }
    #[test]
    fn loop_bounds_are_not_ignored() {
        let code = vec![
            I::LdU64(0),
            I::StLoc(1),
            I::CopyLoc(1),
            I::CopyLoc(0),
            I::Lt,
            I::BrFalse(11),
            I::MoveLoc(1),
            I::LdU64(1),
            I::Add,
            I::StLoc(1),
            I::Branch(2),
            I::MoveLoc(1),
            I::Ret,
        ];
        let a = module(vec![T::U64], vec![T::U64], vec![T::U64], code.clone());
        let mut b = code.clone();
        b[4] = I::Ge;
        b[5] = I::BrTrue(11);
        check(
            a.clone(),
            module(vec![T::U64], vec![T::U64], vec![T::U64], b),
            true,
        );
        let mut b = code;
        b[4] = I::Le;
        check(
            a,
            module(vec![T::U64], vec![T::U64], vec![T::U64], b),
            false,
        );
    }
    #[test]
    fn call_order_is_never_commuted() {
        // Two distinct opaque native callees with the same signature.
        let mut a = module(
            vec![T::U64],
            vec![T::U64],
            vec![],
            vec![I::MoveLoc(0), I::Ret],
        );
        for name in [2, 3] {
            let mut handle = a.function_handles[0].clone();
            handle.name = ff::IdentifierIndex(name);
            a.function_handles.push(handle);
            a.function_defs.push(ff::FunctionDefinition {
                function: ff::FunctionHandleIndex((a.function_handles.len() - 1) as u16),
                visibility: ff::Visibility::Private,
                is_entry: false,
                acquires_global_resources: vec![],
                code: None,
            });
        }
        a.function_defs[0].code.as_mut().unwrap().code = vec![
            I::MoveLoc(0),
            I::Call(ff::FunctionHandleIndex(1)),
            I::Call(ff::FunctionHandleIndex(2)),
            I::Ret,
        ];
        let mut b = a.clone();
        b.function_defs[0].code.as_mut().unwrap().code = vec![
            I::MoveLoc(0),
            I::Call(ff::FunctionHandleIndex(2)),
            I::Call(ff::FunctionHandleIndex(1)),
            I::Ret,
        ];
        move_bytecode_verifier::verify_module_unmetered(&a).unwrap();
        move_bytecode_verifier::verify_module_unmetered(&b).unwrap();
        check(a, b, false);
    }

    fn source(m: &ff::CompiledModule) -> String {
        let mut bytes = vec![];
        m.serialize_with_version(m.version, &mut bytes).unwrap();
        crate::decompile_verified_bytecode(&bytes).unwrap().0
    }
    fn add_void_native(m: &mut ff::CompiledModule) {
        let mut handle = m.function_handles[0].clone();
        handle.name = ff::IdentifierIndex(3); // x
        handle.parameters = ff::SignatureIndex(0);
        handle.return_ = ff::SignatureIndex(0);
        m.function_handles.push(handle);
        m.function_defs.push(ff::FunctionDefinition {
            function: ff::FunctionHandleIndex((m.function_handles.len() - 1) as u16),
            visibility: ff::Visibility::Private,
            is_entry: false,
            acquires_global_resources: vec![],
            code: None,
        });
    }

    #[test]
    fn mutable_call_result_cannot_borrow_the_read_only_argument() {
        let make = |early_move: bool, key: u8| {
            let mutable = T::MutableReference(Box::new(T::U64));
            let immutable = T::Reference(Box::new(T::U64));
            let mut m = module(
                vec![T::U64; 3],
                vec![T::U64; 2],
                vec![mutable.clone(), T::U64],
                vec![I::MoveLoc(1), I::MoveLoc(0), I::Ret],
            );
            add_void_native(&mut m);
            m.function_handles[1].parameters = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures
                .push(ff::Signature(vec![mutable.clone(), immutable]));
            m.function_handles[1].return_ = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![mutable]));
            let mut ops = vec![
                I::MutBorrowLoc(0),
                I::ImmBorrowLoc(key),
                I::Call(ff::FunctionHandleIndex(1)),
                I::StLoc(3),
            ];
            // The read-only key can move before or after reading the result.
            if early_move {
                ops.extend([I::MoveLoc(1), I::MoveLoc(3), I::ReadRef]);
            } else {
                ops.extend([
                    I::MoveLoc(3),
                    I::ReadRef,
                    I::StLoc(4),
                    I::MoveLoc(1),
                    I::MoveLoc(4),
                ]);
            }
            ops.push(I::Ret);
            m.function_defs[0].code.as_mut().unwrap().code = ops;
            move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
            m
        };
        check(make(true, 1), make(false, 1), true);
        check(make(true, 1), make(false, 2), false);
    }

    #[test]
    fn normalized_comparison_checks_even_discarded_callee_return_types() {
        let make = |ty| {
            let mut m = module(vec![], vec![], vec![], vec![I::Ret]);
            add_void_native(&mut m);
            m.function_handles[1].return_ = ff::SignatureIndex(m.signatures.len() as u16);
            m.signatures.push(ff::Signature(vec![ty]));
            m.function_defs[0].code.as_mut().unwrap().code =
                vec![I::Call(ff::FunctionHandleIndex(1)), I::Pop, I::Ret];
            move_bytecode_verifier::verify_module_unmetered(&m).unwrap();
            m
        };
        let (a, b) = (make(T::U64), make(T::U8));
        let mut pool = RcPool::new();
        let x = Module::new(&mut pool, &a, true);
        let y = Module::new(&mut pool, &b, true);
        let f = x.functions.values().next().unwrap();
        let g = y.functions.values().next().unwrap();
        assert!(f.equivalent(g));
        assert!(!normalized_identical(f, g));
        assert_eq!(compare(f, g).status, "unverified");
    }

    #[test]
    fn rejects_operator_and_cast_substitutions_with_unchanged_totals() {
        let m = module(
            vec![T::U64, T::U64], vec![T::U128], vec![],
            vec![I::MoveLoc(0), I::MoveLoc(1), I::Add, I::CastU128, I::Ret],
        );
        let text = source(&m);
        for (old, new) in [(" + ", " - "), (" as u128", " as u64")] {
            let changed = text.replace(old, new);
            assert_ne!(changed, text);
            assert!(crate::coverage::check(&m, &changed, false).iter()
                .any(|w| w.contains("operation coverage mismatch")));
        }
    }

    #[test]
    fn reconstruction_does_not_delay_arithmetic_past_a_void_call() {
        let mut m = module(
            vec![T::U64, T::U64],
            vec![T::U64],
            vec![],
            vec![I::MoveLoc(0), I::MoveLoc(1), I::Div, I::Ret],
        );
        add_void_native(&mut m);
        m.function_defs[0]
            .code
            .as_mut()
            .unwrap()
            .code
            .insert(3, I::Call(ff::FunctionHandleIndex(1)));
        let source = source(&m);
        assert!(
            source.find(" / ").unwrap() < source.find("::x()").unwrap(),
            "{source}"
        );
    }
    #[test]
    fn reconstruction_does_not_delay_a_call_past_another_call() {
        let mut m = module(vec![], vec![T::U64], vec![], vec![I::LdU64(0), I::Ret]);
        let mut handle = m.function_handles[0].clone();
        handle.name = ff::IdentifierIndex(2); // Bar
        m.function_handles.push(handle);
        m.function_defs.push(ff::FunctionDefinition {
            function: ff::FunctionHandleIndex(1),
            visibility: ff::Visibility::Private,
            is_entry: false,
            acquires_global_resources: vec![],
            code: None,
        });
        add_void_native(&mut m);
        m.function_defs[0].code.as_mut().unwrap().code = vec![
            I::Call(ff::FunctionHandleIndex(1)),
            I::Call(ff::FunctionHandleIndex(2)),
            I::Ret,
        ];
        let source = source(&m);
        assert!(
            source.find("::Bar()").unwrap() < source.find("::x()").unwrap(),
            "{source}"
        );
    }
    #[test]
    fn reconstruction_snapshots_reads_before_writes() {
        let m = module(
            vec![T::MutableReference(Box::new(T::U64))],
            vec![T::U64],
            vec![],
            vec![
                I::CopyLoc(0),
                I::ReadRef,
                I::LdU64(9),
                I::MoveLoc(0),
                I::WriteRef,
                I::Ret,
            ],
        );
        let source = source(&m);
        assert!(
            source.find("= *l0").unwrap() < source.find("= 9u64").unwrap(),
            "{source}"
        );
    }
    #[test]
    fn reconstruction_snapshots_locals_before_reassignment() {
        let m = module(
            vec![T::U64],
            vec![T::U64],
            vec![],
            vec![I::CopyLoc(0), I::LdU64(9), I::StLoc(0), I::Ret],
        );
        let source = source(&m);
        assert!(source.contains("let reg_0 = l0;"), "{source}");
        assert!(source.contains("return reg_0"), "{source}");
    }
    #[test]
    fn pure_pack_can_move_but_its_field_value_cannot_change() {
        let mut a = module(
            vec![],
            vec![T::Datatype(ff::DatatypeHandleIndex(0))],
            vec![],
            vec![I::LdU64(1), I::Pack(ff::StructDefinitionIndex(0)), I::Ret],
        );
        add_void_native(&mut a);
        a.function_defs[0]
            .code
            .as_mut()
            .unwrap()
            .code
            .insert(2, I::Call(ff::FunctionHandleIndex(1)));
        let mut b = a.clone();
        b.function_defs[0].code.as_mut().unwrap().code = vec![
            I::Call(ff::FunctionHandleIndex(1)),
            I::LdU64(1),
            I::Pack(ff::StructDefinitionIndex(0)),
            I::Ret,
        ];
        move_bytecode_verifier::verify_module_unmetered(&a).unwrap();
        move_bytecode_verifier::verify_module_unmetered(&b).unwrap();
        check(a.clone(), b.clone(), true);
        b.function_defs[0].code.as_mut().unwrap().code[1] = I::LdU64(2);
        check(a, b, false);
    }
    #[test]
    fn u256_immediate_and_constant_agree_only_for_the_same_value() {
        let a = module(
            vec![],
            vec![T::U256],
            vec![],
            vec![I::LdU256(Box::new(0u64.into())), I::Ret],
        );
        let mut b = a.clone();
        b.constant_pool.push(ff::Constant {
            type_: T::U256,
            data: vec![0; 32],
        });
        b.function_defs[0].code.as_mut().unwrap().code[0] = I::LdConst(ff::ConstantPoolIndex(0));
        move_bytecode_verifier::verify_module_unmetered(&b).unwrap();
        check(a.clone(), b.clone(), true);
        b.constant_pool[0].data[0] = 1;
        check(a, b, false);
    }
}
